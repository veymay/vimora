//! Keeps the PC reachable: a computer with Vimora does not go to sleep or hibernate, so the
//! teacher can always reach it. The screen may still switch off. On a laptop the lid and the
//! sleep button do nothing while it is plugged in (on battery the lid still sleeps, so a closed
//! laptop does not cook in a bag).

/// Called once by the service. Lives as long as the service does.
pub fn keep_awake() {
    #[cfg(windows)]
    {
        std::thread::spawn(power_plan);
        let _ = std::thread::Builder::new()
            .name("keep-awake".into())
            .spawn(|| {
                use windows_sys::Win32::System::Power::{
                    SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
                };
                loop {
                    // The state lasts while this thread lives; refreshed in case it was reset.
                    unsafe {
                        SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
                    }
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
            });
    }
    #[cfg(not(windows))]
    {
        // Sleep and hibernation are switched off until the next boot (done again at every
        // start of the service, and gone by itself once Vimora is removed).
        let _ = std::process::Command::new("systemctl")
            .args(["mask", "--runtime"])
            .args(SLEEP_TARGETS)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        // An inhibitor lock held by a child process; it goes away with the service.
        let _ = std::process::Command::new("systemd-inhibit")
            .args([
                "--what=sleep:idle",
                "--who=VIMORA",
                "--why=Classroom agent must stay reachable",
                "--mode=block",
                "sleep",
                "infinity",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[cfg(not(windows))]
const SLEEP_TARGETS: [&str; 5] = [
    "sleep.target",
    "suspend.target",
    "hibernate.target",
    "hybrid-sleep.target",
    "suspend-then-hibernate.target",
];

/// The current Windows power plan: no sleeping on its own, and the network stays on. A setting
/// this computer does not have is simply refused.
#[cfg(windows)]
fn power_plan() {
    const WIFI: &str = "19cbb8fa-5279-450e-9fac-8a3d5fedd0c1";
    const WIFI_SAVING: &str = "12bbebe6-58d6-4636-95bb-3217ef867c1a";
    let run = |args: &[&str]| {
        let _ = crate::sh::run("powercfg", args);
    };
    for name in [
        "standby-timeout-ac",
        "standby-timeout-dc",
        "hibernate-timeout-ac",
        "hibernate-timeout-dc",
    ] {
        run(&["/change", name, "0"]);
    }
    let set = |power: &str, group: &str, setting: &str, value: &str| {
        run(&[power, "SCHEME_CURRENT", group, setting, value]);
    };
    for power in ["/setacvalueindex", "/setdcvalueindex"] {
        set(power, "SUB_NONE", "CONNECTIVITYINSTANDBY", "1");
        set(power, WIFI, WIFI_SAVING, "0");
    }
    set("/setacvalueindex", "SUB_BUTTONS", "LIDACTION", "0");
    set("/setacvalueindex", "SUB_BUTTONS", "SBUTTONACTION", "0");
    run(&["/setactive", "SCHEME_CURRENT"]);
}
