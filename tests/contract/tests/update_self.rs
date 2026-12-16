//! Self-updater failures must remain failures, including in a mixed batch.

use quantex_contract_tests::Sandbox;

#[test]
fn untracked_script_guidance_adopts_the_existing_install_before_updating() {
    let sandbox = Sandbox::new();
    sandbox.fake_tool(
        "agy",
        "if [ \"$1\" = update ]; then echo fake-self-update >&2; exit 0; fi\necho 1.5.13",
        "if \"%~1\"==\"update\" (\r\n echo fake-self-update 1>&2\r\n exit /b 0\r\n)\r\necho 1.5.13",
    );
    let run = sandbox.run(["update", "antigravity", "--json"]);
    assert_eq!(run.code, 0, "{run:?}");
    let result = &run.json()["data"]["results"][0];
    assert_eq!(result["status"], "manual-required");
    assert!(
        result["message"]
            .as_str()
            .unwrap()
            .contains("quantex install antigravity")
    );
    assert!(!run.stderr.contains("fake-self-update"));
    let doctor = sandbox.run(["doctor", "--json"]).json();
    let issue = doctor["data"]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|issue| issue["code"] == "AGENT_UNTRACKED_IN_PATH")
        .unwrap();
    assert!(issue["message"].as_str().unwrap().contains("without reinstalling"));
    assert_eq!(
        issue["suggestedCommands"],
        serde_json::json!(["quantex info antigravity --json", "quantex install antigravity"])
    );

    let plan = sandbox.run(["install", "antigravity", "--dry-run", "--json"]);
    assert_eq!(plan.code, 0, "{plan:?}");
    assert!(
        plan.json()["warnings"][0]["message"]
            .as_str()
            .unwrap()
            .contains("would record the existing")
    );
    assert!(sandbox.read_state().is_none());
    let install = sandbox.run(["install", "antigravity", "--json"]);
    assert_eq!(install.code, 0, "{install:?}");
    assert_eq!(
        sandbox.read_state().unwrap()["installedAgents"]["antigravity"]["installType"],
        "script"
    );
    let update = sandbox.run(["update", "antigravity", "--json"]);
    assert_eq!(update.code, 0, "{update:?}");
    assert_eq!(update.json()["data"]["results"][0]["status"], "up-to-date");
    assert!(update.stderr.contains("fake-self-update"), "{update:?}");
}

fn cursor_install() -> Sandbox {
    let sandbox = Sandbox::new();
    sandbox.write_state(r#"{"installedAgents":{"cursor":{"agentName":"cursor","installType":"script"}},"self":{}}"#);
    sandbox.fake_tool(
        "agent",
        "if [ \"$1\" = update ]; then echo '[unauthenticated]' >&2; exit 1; fi\necho 2025.10.01",
        "if \"%~1\"==\"update\" (\r\n echo [unauthenticated] 1>&2\r\n exit /b 1\r\n)\r\necho 2025.10.01",
    );
    sandbox
}

#[test]
fn a_failed_self_update_with_an_unchanged_install_is_still_a_failure() {
    let sandbox = cursor_install();
    let before = sandbox.read_state();
    let run = sandbox.run(["update", "cursor", "--json"]);
    let envelope = run.json();
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "UPDATE_FAILED");
    assert_eq!(envelope["data"]["results"][0]["status"], "failed");
    assert!(run.stderr.contains("[unauthenticated]"), "{run:?}");
    assert!(
        envelope["data"]["results"][0]["message"]
            .as_str()
            .unwrap()
            .contains("[unauthenticated]")
    );
    assert_eq!(sandbox.read_state(), before);
    let info = sandbox.run(["info", "cursor", "--json"]).json();
    assert_eq!(info["data"]["inspection"]["installedVersion"], "2025.10.01");
}

#[test]
fn a_failed_self_update_that_removes_the_install_is_still_a_failure() {
    let sandbox = cursor_install();
    sandbox.fake_tool(
        "agent",
        "if [ \"$1\" = update ]; then rm -f \"$0\"; exit 1; fi\necho 2025.10.01",
        "if \"%~1\"==\"update\" (\r\n del \"%~f0\"\r\n exit /b 1\r\n)\r\necho 2025.10.01",
    );
    let run = sandbox.run(["update", "cursor", "--json"]);
    let envelope = run.json();
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(envelope["error"]["code"], "UPDATE_FAILED");
    assert_eq!(envelope["data"]["results"][0]["status"], "failed");
    let info = sandbox.run(["info", "cursor", "--json"]).json();
    assert_eq!(info["data"]["inspection"]["installed"], false);
}

#[test]
fn batch_update_continues_after_a_failed_self_updater_and_reports_both_results() {
    let sandbox = cursor_install();
    sandbox.write_state(
        r#"{"installedAgents":{"cursor":{"agentName":"cursor","installType":"script"},"grok":{"agentName":"grok","installType":"script"}},"self":{}}"#,
    );
    sandbox.fake_tool(
        "grok",
        "if [ \"$1\" = update ]; then echo 1.1.0 > \"$HOME/grok-version\"; exit 0; fi\ncat \"$HOME/grok-version\" 2>/dev/null || echo 1.0.0",
        "if \"%~1\"==\"update\" (\r\n echo 1.1.0>\"%USERPROFILE%\\grok-version\"\r\n exit /b 0\r\n)\r\nif exist \"%USERPROFILE%\\grok-version\" (type \"%USERPROFILE%\\grok-version\") else (echo 1.0.0)",
    );
    let run = sandbox.run(["update", "--all", "--json"]);
    let envelope = run.json();
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "UPDATE_FAILED");
    let results = envelope["data"]["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{envelope}");
    assert_eq!(results[0]["name"], "cursor");
    assert_eq!(results[0]["status"], "failed");
    assert_eq!(results[1]["name"], "grok");
    assert_eq!(results[1]["status"], "updated");
    assert_eq!(results[1]["latestVersion"], "1.1.0");
    assert!(run.stderr.contains("[unauthenticated]"), "{run:?}");
    assert!(
        envelope["data"]["results"][0]["message"]
            .as_str()
            .unwrap()
            .contains("[unauthenticated]")
    );
}

#[test]
fn vendor_network_failures_are_attached_to_the_agent_result() {
    for (name, binary, error) in [
        ("cursor", "agent", "Error: Update failed: [unavailable]"),
        (
            "antigravity",
            "agy",
            "manifest https://updates.example/manifests/darwin_arm64.json: unexpected EOF",
        ),
    ] {
        let sandbox = Sandbox::new();
        sandbox.write_state(
            &serde_json::json!({"installedAgents":{name:{"agentName":name,"installType":"script"}},"self":{}})
                .to_string(),
        );
        sandbox.fake_tool(
            binary,
            &format!("if [ \"$1\" = update ]; then echo '{error}' >&2; exit 7; fi\necho 1.0.0"),
            &format!("if \"%~1\"==\"update\" (\r\n echo {error} 1>&2\r\n exit /b 7\r\n)\r\necho 1.0.0"),
        );
        let run = sandbox.run(["update", name, "--json"]);
        assert_eq!(run.code, 1, "{run:?}");
        let result = run.json();
        let row = &result["data"]["results"][0];
        assert_eq!(row["name"], name);
        assert_eq!(row["status"], "failed");
        let message = row["message"].as_str().unwrap();
        assert!(message.contains("exit code 7"), "{message}");
        assert!(message.contains(error), "{message}");
        assert!(run.stderr.contains(error));
    }
}

#[test]
fn failure_diagnostics_are_bounded_and_plain_text_while_stderr_is_preserved() {
    let sandbox = cursor_install();
    let noisy = format!("{}\u{1b}[31mnetwork unavailable\u{1b}[0m", "x".repeat(5000));
    sandbox.fake_tool(
        "agent",
        &format!("if [ \"$1\" = update ]; then printf '%s\\n' '{noisy}' >&2; exit 1; fi\necho 1.0.0"),
        &format!("if \"%~1\"==\"update\" (\r\n echo {noisy} 1>&2\r\n exit /b 1\r\n)\r\necho 1.0.0"),
    );
    let run = sandbox.run(["update", "cursor", "--json"]);
    assert_eq!(run.code, 1, "{run:?}");
    let envelope = run.json();
    let message = envelope["data"]["results"][0]["message"].as_str().unwrap();
    assert!(message.ends_with("network unavailable"), "{message}");
    assert!(message.chars().count() < 1200);
    assert!(!message.contains('\u{1b}'));
    assert!(run.stderr.contains(&noisy));
}

#[cfg(unix)]
#[test]
fn missing_cursor_version_retries_only_the_probe() {
    for recover in [true, false] {
        let sandbox = cursor_install();
        sandbox.fake_tool(
            "agent",
            r#"
if [ "$1" = update ]; then echo update >> "$HOME/calls"; exit 0; fi
echo probe >> "$HOME/calls"
if [ -f "$HOME/recover" ] && [ -f "$HOME/tried" ]; then echo 2026.12.10-bbb5732; exit 0; fi
touch "$HOME/tried"
exit 1"#,
            "",
        );
        if recover {
            std::fs::write(sandbox.home().join("recover"), "").unwrap();
        }
        let run = sandbox.run(["update", "--all", "--managed", "--json"]);
        let row = &run.json()["data"]["results"][0];
        let calls = std::fs::read_to_string(sandbox.home().join("calls")).unwrap();
        if recover {
            assert_eq!(row["status"], "up-to-date", "{run:?}");
            assert_eq!(calls, "probe\nprobe\nupdate\nprobe\n");
        } else {
            assert_eq!(run.code, 1, "{run:?}");
            assert_eq!(row["status"], "failed");
            assert!(row["message"].as_str().unwrap().contains("version is unknown"));
            assert_eq!(calls, "probe\nprobe\n");
        }
    }
}

#[cfg(unix)]
#[test]
fn cursor_fallback_uses_only_the_active_installation() {
    use std::fs;
    let sandbox = cursor_install();
    let root = sandbox.home().join(".local/share/cursor-agent/versions");
    let link = sandbox.bin_dir().join("agent");
    fs::create_dir_all(root.join("2027.01.01-1234567")).unwrap();
    for version in ["invalid-1234567", "2026.12.10-bbb5732"] {
        let dir = root.join(version);
        fs::create_dir_all(&dir).unwrap();
        fs::remove_file(&link).unwrap();
        let tool = sandbox.fake_tool("agent", "echo probe-error >&2; exit 7", "");
        fs::rename(tool, dir.join("cursor-agent")).unwrap();
        std::os::unix::fs::symlink(dir.join("cursor-agent"), &link).unwrap();
        let run = sandbox.run(["update", "cursor", "--dry-run", "--json"]);
        assert!(run.stderr.contains("exit code 7 probe-error"), "{run:?}");
        let row = &run.json()["data"]["results"][0];
        if version.starts_with("invalid") {
            assert_eq!(row["status"], "failed");
        } else {
            assert_eq!(row["installedVersion"], version);
            assert_eq!(row["status"], "planned");
            assert!(run.stderr.contains("active installation directory"));
        }
    }
}
