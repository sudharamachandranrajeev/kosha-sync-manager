//! Device names. Each device records itself in the account once, under the computer's name, so
//! the others can say "made on work-laptop" instead of showing a device id. A name can be
//! changed later from any device.

use std::collections::HashMap;

use crate::engine::Kosha;
use crate::hub::DeviceRow;
use crate::{Error, Result, now_secs};

const DAY: u64 = 24 * 3600;

/// This computer's name, as the system knows it.
pub fn this_device_name() -> String {
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    #[cfg(not(windows))]
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .unwrap_or_default();
    let name = name.trim();
    if name.is_empty() || name == "localhost" {
        format!("{} device", std::env::consts::OS)
    } else {
        name.to_string()
    }
}

/// What to call the device whose id starts with `prefix` (conflict names and histories keep
/// only the start of an id).
pub fn name_for(devices: &HashMap<String, DeviceRow>, me: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return "another device".into();
    }
    if me.starts_with(prefix) {
        return "this device".into();
    }
    devices
        .iter()
        .find(|(id, _)| id.starts_with(prefix))
        .map_or_else(|| format!("device {prefix}"), |(_, d)| d.name.clone())
}

impl Kosha {
    /// Record this device in the account: its name the first time, then at most once a day
    /// that it is still in use.
    pub fn announce(&self) -> Result<()> {
        let id = self.hub.device_id()?;
        let now = now_secs();
        let row = match self.hub.devices()?.remove(&id) {
            Some(r) if now < r.seen + DAY => return Ok(()),
            Some(r) => DeviceRow { seen: now, ..r },
            None => DeviceRow {
                name: this_device_name(),
                platform: std::env::consts::OS.into(),
                seen: now,
            },
        };
        self.hub.set_device(&id, &row)
    }

    /// This device's name in the account (the computer's name until someone changes it).
    pub fn device_name(&self) -> String {
        let id = self.hub.device_id().unwrap_or_default();
        self.hub
            .devices()
            .ok()
            .and_then(|mut d| d.remove(&id))
            .map_or_else(this_device_name, |d| d.name)
    }

    pub fn rename_device(&self, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 60 {
            return Err(Error::Message(
                "a device name needs 1 to 60 characters".into(),
            ));
        }
        let id = self.hub.device_id()?;
        let row = match self.hub.devices()?.remove(&id) {
            Some(r) => DeviceRow {
                name: name.into(),
                ..r
            },
            None => DeviceRow {
                name: name.into(),
                platform: std::env::consts::OS.into(),
                seen: now_secs(),
            },
        };
        self.hub.set_device(&id, &row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_id_prefixes() {
        let mut d = HashMap::new();
        d.insert(
            "abc123ffff".to_string(),
            DeviceRow {
                name: "work-laptop".into(),
                platform: "linux".into(),
                seen: 0,
            },
        );
        assert_eq!(name_for(&d, "zzz999", "abc123"), "work-laptop");
        assert_eq!(name_for(&d, "abc123ffff", "abc123"), "this device");
        assert_eq!(name_for(&d, "zzz999", "def456"), "device def456");
        assert_eq!(name_for(&d, "zzz999", ""), "another device");
        assert!(!this_device_name().is_empty());
    }
}
