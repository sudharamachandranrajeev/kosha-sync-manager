//! Is this computer on battery, or on a metered connection (a phone hotspot, a capped plan)?
//! The background loop can wait while either is true. A question the system cannot answer
//! counts as "no", so syncing never stops because of a missing tool.

use std::sync::OnceLock;

/// Answers `(on battery, metered)`.
type Source = Box<dyn Fn() -> (bool, bool) + Send + Sync>;

/// Where the answers come from on a system the engine cannot ask by itself (Android, where only
/// the app's Java side can). Set once, at start.
static SOURCE: OnceLock<Source> = OnceLock::new();

/// Let the app answer for the system. Only the first call counts.
pub fn set_source(f: impl Fn() -> (bool, bool) + Send + Sync + 'static) {
    let _ = SOURCE.set(Box::new(f));
}

/// On battery power, with no charger connected.
pub fn on_battery() -> bool {
    SOURCE.get().map_or_else(imp::on_battery, |f| f().0)
}

/// The connection to the internet is metered, or the system guesses so.
pub fn metered() -> bool {
    SOURCE.get().map_or_else(imp::metered, |f| f().1)
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::Path;

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    pub fn on_battery() -> bool {
        let Ok(supplies) = std::fs::read_dir("/sys/class/power_supply") else {
            return false;
        };
        let mut discharging = false;
        for s in supplies.filter_map(|e| e.ok()).map(|e| e.path()) {
            match read(&s.join("type")).as_str() {
                "Mains" | "USB" if read(&s.join("online")) == "1" => return false,
                "Battery" if read(&s.join("status")) == "Discharging" => discharging = true,
                _ => {}
            }
        }
        discharging
    }

    /// NetworkManager's `Metered` property: 1 yes, 3 guessed yes (0 unknown, 2 no, 4 guessed no).
    pub fn metered() -> bool {
        let out = std::process::Command::new("busctl")
            .args([
                "get-property",
                "org.freedesktop.NetworkManager",
                "/org/freedesktop/NetworkManager",
                "org.freedesktop.NetworkManager",
                "Metered",
            ])
            .stderr(std::process::Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => parse_metered(&String::from_utf8_lossy(&o.stdout)),
            _ => false,
        }
    }

    pub fn parse_metered(s: &str) -> bool {
        matches!(s.trim(), "u 1" | "u 3")
    }
}

#[cfg(windows)]
mod imp {
    use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    pub fn on_battery() -> bool {
        let mut s = SYSTEM_POWER_STATUS::default();
        // ACLineStatus: 0 offline, 1 online, 255 unknown.
        unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.ACLineStatus == 0
    }

    pub fn metered() -> bool {
        let cost = NetworkInformation::GetInternetConnectionProfile()
            .and_then(|p| p.GetConnectionCost())
            .and_then(|c| c.NetworkCostType());
        matches!(cost, Ok(t) if t == NetworkCostType::Fixed || t == NetworkCostType::Variable)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    pub fn on_battery() -> bool {
        false
    }
    pub fn metered() -> bool {
        false
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn network_manager_values() {
        use super::imp::parse_metered;
        assert!(parse_metered("u 1\n") && parse_metered("u 3"));
        assert!(
            !parse_metered("u 0")
                && !parse_metered("u 2")
                && !parse_metered("u 4")
                && !parse_metered("")
        );
        // Whatever this computer says, asking does not fail.
        let _ = (super::on_battery(), super::metered());
    }
}
