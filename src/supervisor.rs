use std::io::Read;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};

const RESTART_AFTER: Duration = Duration::from_secs(3);
#[cfg(windows)]
const LOG_LIMIT: u64 = 10 * 1024 * 1024;

pub fn run() -> Result<()> {
    let exe = std::env::current_exe().context("find the conflux binary")?;
    #[cfg(windows)]
    crate::tray::open_with_service();
    loop {
        let (mut workers_alive, lifeline) = std::io::pipe().context("create the worker lifeline")?;
        let spawned = Command::new(&exe).arg("worker").stdin(lifeline).spawn();
        match spawned {
            Ok(mut worker) => {
                std::thread::spawn(move || {
                    let _ = worker.wait();
                });
                let _ = workers_alive.read_to_end(&mut Vec::new());
                tracing::warn!("every conflux worker stopped; starting a new one");
            }
            Err(e) => tracing::error!("could not start the conflux worker: {e}"),
        }
        std::thread::sleep(RESTART_AFTER);
    }
}

#[cfg(windows)]
pub fn log_to_file() -> Result<()> {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
    let log = crate::config::Paths::from_env()?.log_file();
    std::fs::create_dir_all(log.parent().context("find the log folder")?)?;
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let _ = std::fs::rename(&log, log.with_extension("log.old"));
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("open {}", log.display()))?;
    eprintln!("conflux logs to {}", log.display());
    let handle = file.into_raw_handle();
    for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        if unsafe { SetStdHandle(id, handle) } == 0 {
            return Err(std::io::Error::last_os_error()).context("send output to the log file");
        }
    }
    Ok(())
}
