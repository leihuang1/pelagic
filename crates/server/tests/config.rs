use std::process::Command;

#[test]
fn renamed_variables_fail_closed_and_never_print_the_secret() {
    for suffix in [
        "AUTH_TOKEN",
        "LISTEN",
        "SOLVER_THREADS",
        "WORKERS",
        "REQUEST_TIMEOUT_SECONDS",
        "MAX_BODY_BYTES",
        "MAX_JSON_RESPONSE_BYTES",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_pelagic-server"))
            .env_clear()
            .env(format!("BELLHOP_{suffix}"), "retired-secret")
            // Never start a listener, even if the guard regresses.
            .args(["--workers", "0"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(err.contains(&format!("PELAGIC_SERVER_{suffix}")), "{err}");
        assert!(!err.contains("retired-secret"));
    }
}

#[test]
fn help_documents_both_models_and_hides_the_token() {
    let output = Command::new(env!("CARGO_BIN_EXE_pelagic-server"))
        .env("PELAGIC_SERVER_AUTH_TOKEN", "new-secret")
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for name in [
        "PELAGIC_SERVER_AUTH_TOKEN",
        "BELLHOP_MAX_RAYS",
        "KRAKEN_MAX_OUTPUT_BYTES",
    ] {
        assert!(help.contains(name));
    }
    assert!(!help.contains("new-secret"));
}
