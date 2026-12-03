//! Windows event log: the `Goatgan` source in the Application log.
//!
//! `service install` registers the source with goatgan.exe as its message
//! file, `service uninstall` removes it. The message table
//! (`windows/eventlog.mc`, linked in by `build.rs`) has one entry per event ID
//! whose text is just the insertion string, so Event Viewer shows the text
//! the service reported, word for word.

/// Registry key of the event source; the MSI writes the same key.
pub const SOURCE_KEY: &str = r"SYSTEM\CurrentControlSet\Services\EventLog\Application\Goatgan";

/// Event IDs, as numbered in `windows/eventlog.mc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Event {
    /// The service is running and listening (information).
    Started = 1,
    /// The service stopped after a stop request (information).
    Stopped = 2,
    /// The service ended with an error (error).
    Failed = 3,
}

impl Event {
    pub const ALL: [Event; 3] = [Event::Started, Event::Stopped, Event::Failed];
}

#[cfg(windows)]
pub use imp::{register, report, unregister};

#[cfg(windows)]
mod imp {
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::EventLog::{
        DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE,
        EVENTLOG_INFORMATION_TYPE,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE,
        KEY_SET_VALUE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    };

    use super::{Event, SOURCE_KEY};
    use crate::host::WINDOWS_SERVICE_NAME;

    /// EVENTLOG_ERROR_TYPE | EVENTLOG_WARNING_TYPE | EVENTLOG_INFORMATION_TYPE
    const TYPES_SUPPORTED: u32 = 7;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn check(code: u32, what: &str) -> anyhow::Result<()> {
        if code == ERROR_SUCCESS {
            return Ok(());
        }
        let err = std::io::Error::from_raw_os_error(code as i32);
        anyhow::bail!("{what}: {err}")
    }

    /// Creates (or updates) the event source with `exe` as its message file.
    pub fn register(exe: &Path) -> anyhow::Result<()> {
        let mut key: HKEY = null_mut();
        // SAFETY: the strings are NUL-terminated and outlive the calls; `key`
        // is closed below once it is open.
        unsafe {
            check(
                RegCreateKeyExW(
                    HKEY_LOCAL_MACHINE,
                    wide(SOURCE_KEY).as_ptr(),
                    0,
                    null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    null(),
                    &mut key,
                    null_mut(),
                ),
                "create the event log source",
            )?;
            let file: Vec<u8> = wide(&exe.display().to_string())
                .iter()
                .flat_map(|c| c.to_le_bytes())
                .collect();
            let types = TYPES_SUPPORTED.to_le_bytes();
            let res = check(
                RegSetValueExW(
                    key,
                    wide("EventMessageFile").as_ptr(),
                    0,
                    REG_EXPAND_SZ,
                    file.as_ptr(),
                    file.len() as u32,
                ),
                "set EventMessageFile",
            )
            .and_then(|()| {
                check(
                    RegSetValueExW(
                        key,
                        wide("TypesSupported").as_ptr(),
                        0,
                        REG_DWORD,
                        types.as_ptr(),
                        types.len() as u32,
                    ),
                    "set TypesSupported",
                )
            });
            RegCloseKey(key);
            res
        }
    }

    /// Removes the event source. Events already written stay in the log
    /// (Event Viewer can no longer format them once the source is gone).
    pub fn unregister() -> anyhow::Result<()> {
        // SAFETY: NUL-terminated string that outlives the call.
        let code = unsafe { RegDeleteKeyW(HKEY_LOCAL_MACHINE, wide(SOURCE_KEY).as_ptr()) };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        check(code, "remove the event log source")
    }

    /// Writes `text` to the Application log. Failures are only traced: the
    /// event log is a second copy of what the log file already has.
    pub fn report(event: Event, text: &str) {
        let kind = match event {
            Event::Started | Event::Stopped => EVENTLOG_INFORMATION_TYPE,
            Event::Failed => EVENTLOG_ERROR_TYPE,
        };
        let text = wide(text);
        let strings = [text.as_ptr()];
        // SAFETY: the source name and `text` are NUL-terminated and outlive
        // the calls; the handle is checked and released here.
        let ok = unsafe {
            let log = RegisterEventSourceW(null(), wide(WINDOWS_SERVICE_NAME).as_ptr());
            if log.is_null() {
                false
            } else {
                let ok = ReportEventW(
                    log,
                    kind,
                    0,
                    event as u32,
                    null_mut(),
                    1,
                    0,
                    strings.as_ptr(),
                    null(),
                ) != 0;
                DeregisterEventSource(log);
                ok
            }
        };
        if !ok {
            tracing::warn!(err = %std::io::Error::last_os_error(), ?event, "could not write to the event log");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Event;

    /// Reads a MESSAGE_RESOURCE_DATA table: (id, text) for every entry.
    fn message_table(bin: &[u8]) -> Vec<(u32, String)> {
        let u32_at = |o: usize| u32::from_le_bytes(bin[o..o + 4].try_into().unwrap());
        let u16_at = |o: usize| u16::from_le_bytes(bin[o..o + 2].try_into().unwrap());
        let mut out = Vec::new();
        for b in 0..u32_at(0) as usize {
            let block = 4 + b * 12;
            let (low, high) = (u32_at(block), u32_at(block + 4));
            let mut at = u32_at(block + 8) as usize;
            for id in low..=high {
                let (len, flags) = (u16_at(at) as usize, u16_at(at + 2));
                assert_eq!(flags, 1, "message {id} is not Unicode");
                let text: Vec<u16> = (at + 4..at + len)
                    .step_by(2)
                    .map(u16_at)
                    .take_while(|&c| c != 0)
                    .collect();
                out.push((id, String::from_utf16(&text).unwrap()));
                at += len;
            }
        }
        out
    }

    /// The compiled table (windows/MSG00001.bin, generated from eventlog.mc)
    /// has every event ID, each printing only its insertion string.
    #[test]
    fn message_table_matches_event_ids() {
        let bin = include_bytes!("../../windows/MSG00001.bin");
        let ids: Vec<(u32, String)> = Event::ALL
            .iter()
            .map(|&e| (e as u32, "%1%0\r\n".to_string()))
            .collect();
        assert_eq!(message_table(bin), ids);
    }
}
