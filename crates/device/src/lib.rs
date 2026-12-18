use anyhow::{bail, Context, Result};
use hidapi::{HidApi, HidDevice};
use std::time::{Duration, Instant};

use tracing::{debug, info};

use blackshark_protocol::{Report, ResponseStatus, REPORT_LEN};

const VID: u16 = 0x1532;

/// Supported dongles as (USB product ID: u16, proprietary control interface: u8).
const DEVICES: [(u16, u8); 4] = [
    (0x0577, 5), // BlackShark V3 Pro
    (0x0a55, 5), // BlackShark V3 Pro for Xbox
    (0x0565, 3), // BlackShark V2 HS
    (0x057d, 0), // BlackShark V3 X (only HID interface; shares it with other collections)
];

/// Headsets whose battery response has no reliable charging byte; they need the
/// dedicated charging query (protocol `cmd::CHARGING_*`).
const CHARGING_QUERY_PIDS: [u16; 2] = [
    0x0565, // BlackShark V2 HS
    0x057d, // BlackShark V3 X
];

/// Report ID of the control channel, by product ID. Default is `0x02`.
/// The V3 X has no report `0x02`: per its report descriptor the only 63-byte
/// data output is report `0x41` (vendor page 0xFF82).
const REPORT_IDS: [(u16, u8); 1] = [
    (0x057d, 0x41), // BlackShark V3 X
];
const DEFAULT_REPORT_ID: u8 = 0x02;

fn report_id(dev: &HidDevice) -> u8 {
    dev.get_device_info()
        .ok()
        .and_then(|info| {
            REPORT_IDS
                .iter()
                .find(|(pid, _)| *pid == info.product_id())
                .map(|(_, id)| *id)
        })
        .unwrap_or(DEFAULT_REPORT_ID)
}

/// True if `dev` is a headset that needs the dedicated charging query.
/// The V3 Pro (PC and Xbox) reports charging in the battery response instead.
pub fn needs_charging_query(dev: &HidDevice) -> bool {
    dev.get_device_info()
        .is_ok_and(|info| CHARGING_QUERY_PIDS.contains(&info.product_id()))
}

/// Open the BlackShark HID device.
///
/// Must open the proprietary control interface specifically (Interface 5 for V3 Pro, Interface 3 for V2 HS,
/// Interface 0 for V3 X)
/// — the dongle exposes multiple HID interfaces and api.open(VID, PID) picks the first
/// enumerated, which varies across systems.
pub fn open() -> Result<HidDevice> {
    let api = HidApi::new().context("failed to initialise hidapi")?;

    let mut target = None;
    let mut seen = Vec::new();
    for info in api.device_list() {
        if info.vendor_id() == VID {
            let pid = info.product_id();
            let Some((_, target_interface)) =
                DEVICES.iter().find(|(device_pid, _)| *device_pid == pid)
            else {
                continue;
            };
            let path = info.path().to_string_lossy();
            debug!(
                interface = info.interface_number(),
                path = %path,
                pid = pid,
                "found BlackShark hidraw interface"
            );
            // hidapi lists one entry per top-level collection, so one hidraw node
            // can appear several times; report it once.
            let entry = format!("{}=if{}", path, info.interface_number());
            if !seen.contains(&entry) {
                seen.push(entry);
            }
            if info.interface_number() == i32::from(*target_interface) {
                target = Some(info.clone());
            }
        }
    }

    match target {
        None if seen.is_empty() => bail!(
            "BlackShark headset (1532:0577, 1532:0a55 Xbox, 1532:0565 V2 HS, or 1532:057d V3 X) not visible to hidapi — is the dongle plugged in, \
             and does your user have access to /dev/hidraw* (udev rule installed, dongle replugged)?"
        ),
        None => bail!(
            "BlackShark headset found but has no control HID interface (saw: {}) — \
             firmware may use a different interface layout; please report this",
            seen.join(", ")
        ),
        Some(info) => {
            let path = info.path().to_string_lossy().into_owned();
            let dev = info.open_device(&api).with_context(|| {
                format!("found {path} but failed to open it — check udev permissions (ls -l {path})")
            })?;
            info!(
                path = %path,
                release = format_args!("{:#06x}", info.release_number()),
                product = info.product_string().unwrap_or("?"),
                "opened BlackShark control interface"
            );
            Ok(dev)
        }
    }
}

/// The device answered with a failure status (e.g. command not supported by this headset).
#[derive(Debug)]
pub struct DeviceStatusError {
    pub status: ResponseStatus,
    pub raw: u8,
}

impl std::fmt::Display for DeviceStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "device returned error status: {:?} (raw=0x{:02x})",
            self.status, self.raw
        )
    }
}

impl std::error::Error for DeviceStatusError {}

/// The device accepted the write but sent no matching response within the timeout.
///
/// Distinct from an I/O error: the hidraw handle is still valid, but the dongle's
/// wireless link to the headset is not up (headset off, unpaired, or on Bluetooth).
#[derive(Debug)]
pub struct NoResponse;

impl std::fmt::Display for NoResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no response from dongle")
    }
}

impl std::error::Error for NoResponse {}

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const BUSY_RETRIES: u32 = 3;

/// Discard any reports already queued on the interrupt IN endpoint.
///
/// The headset pushes unsolicited reports (e.g. charging-state changes), which would
/// otherwise be read as the reply to the next command.
fn drain(dev: &HidDevice) {
    let mut buf = [0u8; REPORT_LEN];
    while let Ok(n) = dev.read_timeout(&mut buf, 0) {
        if n == 0 {
            break;
        }
        // A late reply to an earlier timed-out command shows up here — worth seeing.
        debug!(rx = %hex(&buf[..n.min(16)]), "discarding queued report");
    }
}

/// Read until a response to `request` arrives (same class, sub=0x01), skipping
/// unsolicited pushes and malformed reports. `Ok(None)` means the deadline passed.
fn read_response(dev: &HidDevice, request: &Report) -> Result<Option<Report>> {
    let class = request.as_bytes()[10];
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut buf = [0u8; REPORT_LEN];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let n = dev
            .read_timeout(&mut buf, remaining.as_millis().max(1) as i32)
            .context("HID read failed")?;
        if n == 0 {
            return Ok(None);
        }
        if n != REPORT_LEN {
            debug!(len = n, "ignoring short report");
            continue;
        }
        if buf[10] == class && buf[11] == 0x01 {
            return Ok(Some(Report::from_bytes(buf)));
        }
        debug!(rx = %hex(&buf[..16]), "ignoring unrelated report");
    }
}

/// Space-separated hex of the report header (enough to see status, class, id, first args).
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Send a report and read back the matching response.
///
/// Errors: an `NoResponse` source means the link is silent; any other error is an
/// I/O failure (device unplugged) or a device-reported failure status.
pub fn send(dev: &HidDevice, report: &Report) -> Result<Report> {
    let id = report_id(dev);
    let owned;
    let report = if id == report.as_bytes()[0] {
        report
    } else {
        owned = report.with_report_id(id);
        &owned
    };
    for _ in 0..BUSY_RETRIES {
        drain(dev);
        debug!(tx = %hex(&report.as_bytes()[..16]), "send");
        dev.write(report.as_bytes()).context("HID write failed")?;
        let Some(response) = read_response(dev, report)? else {
            debug!(
                class = format_args!("{:#04x}", report.as_bytes()[10]),
                "no response within timeout"
            );
            return Err(NoResponse.into());
        };
        debug!(rx = %hex(&response.as_bytes()[..16]), "recv");
        match response.status() {
            ResponseStatus::Ok => return Ok(response),
            ResponseStatus::Busy => std::thread::sleep(Duration::from_millis(150)),
            other => {
                return Err(anyhow::Error::new(DeviceStatusError {
                    status: other,
                    raw: response.as_bytes()[1],
                }));
            }
        }
    }
    bail!("device busy")
}
