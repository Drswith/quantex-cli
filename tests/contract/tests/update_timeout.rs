//! Interrupted updates retain completed work and identify unfinished targets.
use quantex_contract_tests::{Sandbox, seed_latest_version};
use serde_json::json;
use std::fs;

fn batch() -> Sandbox {
    let sandbox = Sandbox::new();
    sandbox.write_state(
        &json!({"installedAgents":{
        "antigravity":{"agentName":"antigravity","installType":"script"},
        "claude":{"agentName":"claude","installType":"bun","packageName":"@anthropic-ai/claude-code"},
        "cursor":{"agentName":"cursor","installType":"script"}
    },"self":{}})
        .to_string(),
    );
    sandbox.fake_tool("agy",
        "if [ \"$1\" = update ]; then echo 1.1.0 > \"$HOME/agy-version\"; fi\ncat \"$HOME/agy-version\" 2>/dev/null || echo 1.0.0",
        "if \"%~1\"==\"update\" echo 1.1.0>\"%USERPROFILE%\\agy-version\"\r\nif exist \"%USERPROFILE%\\agy-version\" (type \"%USERPROFILE%\\agy-version\") else (echo 1.0.0)");
    sandbox.fake_tool("claude", "echo 1.0.0", "echo 1.0.0");
    sandbox.fake_tool(
        "agent",
        "if [ \"$1\" = update ]; then echo ran >> \"$HOME/cursor-updated\"; fi\necho 1.0.0",
        "if \"%~1\"==\"update\" echo ran>>\"%USERPROFILE%\\cursor-updated\"\r\necho 1.0.0",
    );
    sandbox.fake_tool("bun",
        "if [ \"$1\" = update ]; then echo started > \"$HOME/bun-started\"; echo 'Resolving dependencies' >&2; sleep 8; echo escaped > \"$HOME/bun-escaped\"; exit 0; fi\necho '@anthropic-ai/claude-code@1.0.0'",
        "if \"%~1\"==\"update\" (\r\n echo started>\"%USERPROFILE%\\bun-started\"\r\n echo Resolving dependencies 1>&2\r\n ping -n 9 127.0.0.1 > nul\r\n echo escaped>\"%USERPROFILE%\\bun-escaped\"\r\n exit /b 0\r\n)\r\necho @anthropic-ai/claude-code@1.0.0");
    seed_latest_version(&sandbox, "@anthropic-ai/claude-code", "1.1.0");
    sandbox
}

#[test]
fn timeout_keeps_completed_rows_and_runs_the_next_updater_once() {
    quantex_contract_tests::quantex_bin();
    let sandbox = batch();
    let start = std::time::Instant::now();
    let run = sandbox.run(["update", "--all", "--managed", "--json", "--timeout", "3s"]);
    assert!(start.elapsed().as_secs() < 8, "{run:?}");
    assert_eq!(run.code, 10, "{run:?}");
    let result = run.json();
    assert_eq!(result["error"]["code"], "TIMEOUT");
    assert_eq!(result["error"]["details"]["timeoutMs"], 3000);
    let rows = result["data"]["results"].as_array().expect("partial results");
    assert_eq!(rows.len(), 3, "{result}");
    assert_eq!(rows[0]["name"], "antigravity");
    assert_eq!(rows[0]["status"], "updated");
    assert_eq!(rows[0]["latestVersion"], "1.1.0");
    assert_eq!(rows[1]["name"], "claude");
    assert_eq!(rows[1]["status"], "failed");
    assert_eq!(rows[1]["strategy"], "managed/bun");
    let active = rows[1]["message"].as_str().unwrap();
    assert!(active.contains("running") || active.contains("timed out"), "{active}");
    assert_eq!(rows[2]["name"], "cursor");
    assert_eq!(rows[2]["status"], "up-to-date", "{result}");
    assert!(sandbox.home().join("bun-started").exists());
    assert_eq!(
        fs::read_to_string(sandbox.home().join("cursor-updated"))
            .unwrap()
            .trim(),
        "ran"
    );
    assert!(!sandbox.home().join("bun-escaped").exists());
    assert!(run.stderr.contains("Resolving dependencies"), "{run:?}");
    assert_eq!(
        fs::read_to_string(sandbox.home().join("agy-version")).unwrap().trim(),
        "1.1.0"
    );
}

#[test]
fn planning_timeout_does_not_consume_other_agents_budgets() {
    let sandbox = batch();
    sandbox.fake_tool("claude", "sleep 10", "ping -n 11 127.0.0.1 > nul");
    let run = sandbox.run(["update", "--all", "--json", "--timeout", "3s"]);
    assert_eq!(run.code, 10, "{run:?}");
    let data = run.json();
    let rows = &data["data"]["results"];
    assert_eq!(rows[0]["status"], "updated", "{data}");
    assert_eq!(rows[1]["name"], "claude");
    assert!(rows[1]["message"].as_str().unwrap().contains("timed out"));
    assert_eq!(rows[2]["name"], "cursor");
    assert_eq!(rows[2]["status"], "up-to-date");
    assert!(!sandbox.home().join("bun-started").exists());
    assert!(sandbox.home().join("cursor-updated").exists());
}

#[test]
fn single_update_still_obeys_the_command_deadline() {
    let sandbox = batch();
    let run = sandbox.run(["update", "claude", "--json", "--timeout", "2s"]);
    assert_eq!(run.code, 10, "{run:?}");
    assert_eq!(run.json()["error"]["code"], "TIMEOUT");
    assert!(sandbox.home().join("bun-started").exists());
}

#[cfg(unix)]
#[test]
fn planning_and_execution_share_one_budget_per_agent() {
    let sandbox = batch();
    sandbox.fake_tool(
        "agy",
        "if [ \"$1\" = update ]; then sleep 1.5; touch \"$HOME/overran\"; else sleep 1.5; fi\necho 1.0.0",
        "",
    );
    sandbox.fake_tool("bun", "echo '@anthropic-ai/claude-code@1.1.0'", "");
    let run = sandbox.run(["update", "--all", "--managed", "--json", "--timeout", "2s"]);
    assert_eq!(run.code, 10, "{run:?}");
    assert!(
        run.json()["data"]["results"][0]["message"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
    assert!(!sandbox.home().join("overran").exists());
    assert!(sandbox.home().join("cursor-updated").exists());
}

#[cfg(unix)]
#[test]
fn human_batch_stops_timed_out_descendants_and_gives_cursor_its_own_budget() {
    let sandbox = batch();
    sandbox.fake_tool(
        "bun",
        r#"
if [ "$1" = update ]; then
    echo started > "$HOME/bun-started"
    (sleep 4; touch "$HOME/escaped") &
    wait
fi
echo '@anthropic-ai/claude-code@1.0.0'
"#,
        "",
    );
    let run = sandbox.run(["update", "--all", "--managed", "--timeout", "3s"]);
    assert_eq!(run.code, 10, "{run:?}");
    assert!(sandbox.home().join("bun-started").exists());
    assert!(sandbox.home().join("cursor-updated").exists(), "{run:?}");
    // Allow an orphaned child to write its marker without charging Cursor for this wait.
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(!sandbox.home().join("escaped").exists());
}

#[cfg(unix)]
#[test]
fn cancellation_keeps_completed_rows_and_does_not_launch_the_next_updater() {
    let sandbox = batch();
    sandbox.fake_tool("bun",
        "if [ \"$1\" = update ]; then echo started >> \"$HOME/bun-started\"; kill -INT \"$PPID\"; sleep 8; exit 0; fi\necho '@anthropic-ai/claude-code@1.0.0'",
        "");
    let run = sandbox.run(["update", "--all", "--managed", "--json", "--timeout", "15s"]);
    let envelope = run.json();
    assert_eq!(envelope["error"]["code"], "CANCELLED", "{run:?}");
    assert_eq!(envelope["error"]["details"]["signal"], "SIGINT");
    let rows = &envelope["data"]["results"];
    assert_eq!(rows[0]["name"], "antigravity");
    assert_eq!(rows[0]["status"], "updated");
    assert_eq!(rows[1]["status"], "failed");
    assert!(rows[1]["message"].as_str().unwrap().contains("running"));
    assert_eq!(rows[2]["status"], "failed");
    assert!(rows[2]["message"].as_str().unwrap().contains("not started"));
    assert_eq!(
        fs::read_to_string(sandbox.home().join("bun-started")).unwrap(),
        "started\n"
    );
    assert!(!sandbox.home().join("cursor-updated").exists());
}
