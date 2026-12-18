use std::process::Command;

#[test]
fn callback_failure_detail_is_opt_in_and_scoped_to_the_original_error() {
    use conspect_media_crypto::Error;
    use conspect_native_exchange_runtime::failure;
    if std::env::var_os("NATIVE_TEST_CALLBACK_CHILD").is_some() {
        let legacy = failure::decoded_failure(0, &Error::Expired);
        assert_eq!(legacy, "decoded callback");
        assert_eq!(failure::outcome(Ok(Err(legacy))), Some("decoded_callback"));
        failure::install();
        let reason = failure::decoded_failure(1, &Error::Expired);
        assert_eq!(failure::outcome(Ok(Err(reason))), Some("decoded_b_expired"));
        assert_eq!(failure::outcome(Ok(Err("private-canary"))), Some("unknown"));
        assert_eq!(failure::outcome(Ok(Ok(()))), None);
        return;
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .env("NATIVE_TEST_CALLBACK_CHILD", "1")
        .args([
            "--exact",
            "callback_failure_detail_is_opt_in_and_scoped_to_the_original_error",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(child.status.success());
    assert!(child.stderr.is_empty());
    let output = String::from_utf8_lossy(&child.stdout);
    assert!(output.contains("1 passed"));
    assert!(!output.contains("private-canary"));
}

#[test]
fn closed_failure_line_instead_of_legacy_diagnostics() {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_conspect-native-exchange-runtime"));
    cmd.env("CONSPECT_NATIVE_FAILURE_V1", "1");
    let bad = cmd.output().unwrap();
    assert_eq!(bad.status.code(), Some(1));
    assert_eq!(bad.stderr, b"native_failure_v1=usage\n");
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("private-canary");
    let bad = cmd
        .arg("--bootstrap")
        .arg(missing)
        .args([
            "--marker",
            "m",
            "--expected",
            "e",
            "--scenario",
            "credit-cutoff",
        ])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    assert!(bad.stdout.is_empty());
    assert_eq!(bad.stderr, b"native_failure_v1=private_input\n");
}

#[test]
fn worker_panic_is_closed_even_when_join_error_is_swallowed() {
    use conspect_native_exchange_runtime::failure;
    if std::env::var_os("NATIVE_TEST_PANIC_CHILD").is_some() {
        failure::install();
        let _ = std::thread::spawn(|| panic!("private-canary")).join();
        assert_eq!(failure::outcome(Ok(Ok(()))), Some("panic"));
        return;
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .env("NATIVE_TEST_PANIC_CHILD", "1")
        .args([
            "--exact",
            "worker_panic_is_closed_even_when_join_error_is_swallowed",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(child.status.success());
    assert!(child.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&child.stdout).contains("private-canary"));
}
