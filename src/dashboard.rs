use std::{env, ffi::OsStr, path::PathBuf, process::Command};

pub fn journal_path() -> PathBuf {
    env::var_os("ARB_EVENT_LOG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("var/events.jsonl"))
}

pub fn ensure_dashboard() -> Result<(), crate::AnyError> {
    if env::var_os("ARB_NO_DASHBOARD").as_deref() == Some(OsStr::new("1")) {
        return Ok(());
    }
    let status = Command::new("python3")
        .args(["-I", "-B", "dashboard/serve.py", "--ensure", "--journal"])
        .arg(journal_path())
        .status()?;
    if !status.success() {
        return Err("could not start the local dashboard; see dashboard/serve.py --help".into());
    }
    Ok(())
}
