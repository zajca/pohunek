//! `pohunekd --service-config` refuses to start on a value `service.toml`
//! does not accept, and names the key.

// Rust guideline compliant 2026-06-26

#[path = "support/service_file.rs"]
mod service_file;

use std::fs;
use std::os::unix::fs::DirBuilderExt as _;

use pohunek_test_support::bin_exe;
use pohunek_test_support::env::TestEnv;

/// Application directory below each XDG root.
const APP_DIR: &str = "pohunek";

/// A loss group window of zero milliseconds, below the accepted range.
const OUT_OF_RANGE_WINDOW: &str = "[recovery]\nloss_group_window_ms = 0\n";

#[test]
fn an_out_of_range_loss_group_window_refuses_the_start_and_names_the_key() {
    let env = TestEnv::new().expect("private environment");
    let config_dir = env.config_home().join(APP_DIR);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config_dir)
        .expect("the service directory");
    let path = config_dir.join(pohunek_service_config::FILE_NAME);
    service_file::write_service_file(
        &path,
        env.root(),
        &env.state_home().join(APP_DIR),
        &env.runtime_dir().join(APP_DIR),
        &env.cache_home().join(APP_DIR).join("session-tmp"),
        &["PATH".to_owned()],
    );
    let mut text = fs::read_to_string(&path).expect("read the service file");
    text.push('\n');
    text.push_str(OUT_OF_RANGE_WINDOW);
    fs::write(&path, text).expect("write the service file");

    let output = env
        .command(bin_exe("pohunekd"))
        .arg("--service-config")
        .arg(&path)
        .output()
        .expect("run pohunekd");

    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("recovery.loss_group_window_ms"), "{stderr}");
}
