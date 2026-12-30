//! A temporary data directory with the protection the service requires. On
//! Windows the shared TEMP directory is also writable by other accounts, which
//! the private-file checks rightly refuse, so it is restricted to this account.
use tempfile::TempDir;

pub fn private_tempdir() -> TempDir {
    let directory = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    restrict_to_current_account(&directory);
    directory
}

#[cfg(windows)]
fn restrict_to_current_account(directory: &TempDir) {
    let account = format!(
        "{}\\{}",
        std::env::var("USERDOMAIN").unwrap(),
        std::env::var("USERNAME").unwrap()
    );
    let output = std::process::Command::new("icacls")
        .arg(directory.path())
        .args(["/inheritance:r", "/grant:r"])
        .arg(format!("{account}:(OI)(CI)F"))
        .output()
        .expect("icacls is part of Windows");
    assert!(
        output.status.success(),
        "the temporary data directory could not be restricted to this account"
    );
}
