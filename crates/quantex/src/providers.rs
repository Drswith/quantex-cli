//! Package managers and installers: availability, presence probes, and the commands
//! that install, update, and uninstall a provider target.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::Value;

use crate::catalog::{Agent, InstallMethod, Provider};
use crate::context::Context;
use crate::process;
use crate::store::InstalledAgent;

/// Default bound for one read-only provider probe.
const PROBE_BUDGET: Duration = Duration::from_secs(60);

/// What a provider installs: a package name, or a script's install command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTarget {
    pub id: String,
    pub binary_name: Option<String>,
}

/// A provider and the target it manages for one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub provider: Provider,
    pub target: ProviderTarget,
}

impl Binding {
    /// The source an `installedAgents` record names.
    pub fn from_installed(agent: &Agent, state: &InstalledAgent) -> Option<Self> {
        let provider = state.install_type;
        let id = state
            .package_name
            .clone()
            .filter(|name| !name.is_empty())
            .or_else(|| state.command.clone())
            .or_else(|| state.binary_name.clone())
            .or_else(|| match provider {
                Provider::Script => Some(agent.binary_name.clone()),
                other => agent.package_for(other).map(str::to_owned),
            })?;
        let binary_name = if state.binary_name.is_some() || provider == Provider::Script {
            Some(state.binary_name.clone().unwrap_or_else(|| agent.binary_name.clone()))
        } else {
            None
        };
        Some(Self {
            provider,
            target: ProviderTarget { id, binary_name },
        })
    }

    /// The source an install method names.
    pub fn from_method(agent: &Agent, method: &InstallMethod) -> Option<Self> {
        Self::from_installed(agent, &installed_state_for_method(agent, method))
    }
}

/// The `installedAgents` record for a method.
pub fn installed_state_for_method(agent: &Agent, method: &InstallMethod) -> InstalledAgent {
    let binary_name = method.binary_name.clone();
    InstalledAgent {
        agent_name: agent.name.clone(),
        install_type: method.kind,
        binary_name,
        package_install_args: (!method.package_install_args.is_empty()).then(|| method.package_install_args.clone()),
        package_name: crate::observe::method_package(agent, method),
        command: method.command.clone(),
    }
}

/// The result of probing one provider target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    Present {
        version: Option<String>,
    },
    Absent,
    /// The provider's executable is not installed.
    Unavailable(String),
    /// The provider ran but could not say.
    Indeterminate(String),
    /// The probe itself failed.
    Failed(String),
    TimedOut,
}

impl Observed {
    pub fn reason(&self) -> String {
        match self {
            Self::Unavailable(reason) | Self::Indeterminate(reason) | Self::Failed(reason) => reason.clone(),
            Self::TimedOut => "Provider observation timed out.".into(),
            Self::Present { .. } | Self::Absent => String::new(),
        }
    }
}

struct ProbeRun {
    stdout: String,
    stderr: String,
}

enum RunResult {
    Missing,
    Failed,
    TimedOut,
    Done(ProbeRun),
}

fn probe_budget(ctx: &Context) -> Duration {
    ctx.remaining().map_or(PROBE_BUDGET, |left| left.min(PROBE_BUDGET))
}

fn run(ctx: &Context, argv: &[&str]) -> RunResult {
    let Some((program, args)) = argv.split_first() else {
        return RunResult::Failed;
    };
    let Some(path) = process::which(program) else {
        return RunResult::Missing;
    };
    match process::run_captured(&path, args, Some(probe_budget(ctx))) {
        Ok(output) if output.timed_out => {
            if ctx.deadline_passed() {
                ctx.mark_deadline_hit();
            }
            RunResult::TimedOut
        }
        Ok(output) => RunResult::Done(ProbeRun {
            stdout: output.stdout,
            stderr: output.stderr,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => RunResult::Missing,
        Err(_) => RunResult::Failed,
    }
}

fn unavailable(provider: Provider) -> Observed {
    Observed::Unavailable(format!("{} executable is unavailable", provider.as_str()))
}

fn unknown(provider: Provider, target: &ProviderTarget) -> Observed {
    Observed::Indeterminate(format!(
        "{} could not determine whether {} is installed",
        provider.as_str(),
        target.id
    ))
}

fn present(version: Option<String>) -> Observed {
    Observed::Present {
        version: version.filter(|version| !version.is_empty()),
    }
}

/// Probes whether `binding`'s target is installed, as v1's observation registry did.
pub fn observe(ctx: &Context, binding: &Binding) -> Observed {
    let provider = binding.provider;
    let target = &binding.target;
    let done = |result: RunResult| -> Result<ProbeRun, Observed> {
        match result {
            RunResult::Missing => Err(unavailable(provider)),
            RunResult::Failed => Err(unknown(provider, target)),
            RunResult::TimedOut => Err(Observed::TimedOut),
            RunResult::Done(run) => Ok(run),
        }
    };
    match provider {
        Provider::Npm => {
            let run = match done(run(ctx, &["npm", "list", "-g", &target.id, "--depth=0", "--json"])) {
                Ok(run) => run,
                Err(observed) => return observed,
            };
            if run.stdout.trim().is_empty() {
                return unknown(provider, target);
            }
            let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&run.stdout) else {
                return unknown(provider, target);
            };
            if data.contains_key("error") {
                return unknown(provider, target);
            }
            match data.get("dependencies").and_then(|deps| deps.get(&target.id)) {
                Some(entry) if !entry.is_null() => present(entry["version"].as_str().map(str::to_owned)),
                _ => Observed::Absent,
            }
        }
        Provider::Bun => {
            let run = match done(run(ctx, &["bun", "pm", "-g", "ls"])) {
                Ok(run) => run,
                Err(observed) => return observed,
            };
            if run.stdout.trim().is_empty() {
                if run.stderr.contains("No package.json was found for directory") {
                    return Observed::Absent;
                }
                if !run.stderr.contains("Lockfile not found") {
                    return unknown(provider, target);
                }
                return bun_manifest_presence(&target.id).unwrap_or_else(|| unknown(provider, target));
            }
            let marker = format!("{}@", target.id);
            for line in run.stdout.lines() {
                if let Some(token) = line.split_whitespace().last()
                    && let Some(version) = token.strip_prefix(&marker)
                    && !version.is_empty()
                {
                    return present(Some(version.to_owned()));
                }
            }
            if run.stdout.lines().any(|line| {
                line.split_whitespace()
                    .last()
                    .is_some_and(|token| token.starts_with(&marker))
            }) {
                return present(None);
            }
            bun_manifest_presence(&target.id).unwrap_or(Observed::Absent)
        }
        Provider::Script => {
            let Some(binary) = &target.binary_name else {
                return Observed::Indeterminate(format!(
                    "{} candidate does not declare an executable presence probe",
                    provider.as_str()
                ));
            };
            if crate::probe::resolve_executable(std::slice::from_ref(binary)).is_some() {
                present(None)
            } else {
                Observed::Absent
            }
        }
    }
}

fn bun_manifest_presence(package: &str) -> Option<Observed> {
    let root = std::env::var("BUN_INSTALL_GLOBAL_DIR")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::context::home_dir().join(".bun").join("install").join("global"));
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    let Value::Object(manifest) = serde_json::from_str::<Value>(&text).ok()? else {
        return Some(Observed::Indeterminate(format!(
            "bun could not determine whether {package} is installed"
        )));
    };
    for field in [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ] {
        if let Some(entries) = manifest.get(field) {
            let Value::Object(entries) = entries else {
                return Some(Observed::Indeterminate(format!(
                    "bun could not determine whether {package} is installed"
                )));
            };
            if entries.contains_key(package) {
                return Some(present(None));
            }
        }
    }
    Some(Observed::Absent)
}

/// Whether a provider can run here (`<tool> --version` exits 0; script and binary
/// installers only need a shell).
pub fn available(provider: Provider) -> bool {
    crate::probe::installer_available(provider)
}

fn owned(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

/// The command that installs `binding`.
pub fn install_command(binding: &Binding, agent: &Agent) -> Vec<String> {
    let target = &binding.target;
    let mut argv = match binding.provider {
        Provider::Npm => owned(&["npm", "install", "-g", &target.id, &npm_allow_scripts(&target.id)]),
        Provider::Bun => owned(&["bun", "add", "-g", &target.id]),
        Provider::Script => return effect_command(binding, agent),
    };
    argv.shrink_to_fit();
    argv
}

/// npm 12 skips install scripts in `npm install -g` unless they are allowed, and some
/// agents' packages fetch their executable in `postinstall`. Older npm ignores the flag.
fn npm_allow_scripts(package: &str) -> String {
    format!("--allow-scripts={package}")
}

/// A script or binary candidate's effect as an argv.
fn effect_command(binding: &Binding, agent: &Agent) -> Vec<String> {
    let candidate = agent.candidates().iter().find(|candidate| {
        candidate.provider == binding.provider && candidate.command().as_deref() == Some(&binding.target.id)
    });
    match candidate.and_then(|candidate| candidate.target.effect.clone()) {
        Some(crate::catalog::Effect::Executable { command }) => command,
        Some(crate::catalog::Effect::ShellScript { command }) => shell(&command),
        None => shell(&binding.target.id),
    }
}

fn shell(command: &str) -> Vec<String> {
    if cfg!(windows) {
        owned(&["powershell.exe", "-Command", command])
    } else {
        owned(&["sh", "-c", command])
    }
}

/// The command that updates `binding` in place, to the latest release.
pub fn update_command(binding: &Binding) -> Option<Vec<String>> {
    let target = &binding.target;
    Some(match binding.provider {
        Provider::Npm => owned(&[
            "npm",
            "install",
            "-g",
            &format!("{}@latest", target.id),
            &npm_allow_scripts(&target.id),
        ]),
        Provider::Bun => owned(&["bun", "update", "-g", "--latest", &target.id]),
        Provider::Script => return None,
    })
}

/// The command that removes `binding`.
pub fn uninstall_command(binding: &Binding) -> Option<Vec<String>> {
    let target = &binding.target;
    Some(match binding.provider {
        Provider::Npm => owned(&["npm", "uninstall", "-g", &target.id]),
        Provider::Bun => owned(&["bun", "remove", "-g", &target.id]),
        Provider::Script => return None,
    })
}

/// Why a provider command did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationFailure {
    Failed(String),
    TimedOut,
    Cancelled,
}

impl MutationFailure {
    pub fn reason(&self) -> String {
        match self {
            Self::Failed(reason) => reason.clone(),
            Self::TimedOut => "Provider command timed out.".into(),
            Self::Cancelled => "Provider command was cancelled.".into(),
        }
    }
}

/// Runs a provider mutation. Its output goes to the terminal in human mode and to
/// stderr in structured modes, so stdout stays protocol-only.
pub fn run_mutation(ctx: &Context, argv: &[String], description: &str) -> Result<(), MutationFailure> {
    run_provider_command(ctx, argv, description, false)
}

/// Like [`run_mutation`], but in human mode the output is held back and written to
/// stderr only when the command fails, so a routine step stays one line. Failures
/// include a bounded diagnostic tail for update result rows in either output mode.
pub fn run_collapsed_mutation(ctx: &Context, argv: &[String], description: &str) -> Result<(), MutationFailure> {
    run_provider_command(ctx, argv, description, true)
}

fn run_provider_command(
    ctx: &Context,
    argv: &[String],
    description: &str,
    collapse: bool,
) -> Result<(), MutationFailure> {
    let failed = |error: std::io::Error| MutationFailure::Failed(format!("{description}: {error}"));
    let Some((program, args)) = argv.split_first() else {
        return Err(MutationFailure::Failed(format!("{description}: empty command")));
    };
    // An agent's own update command may sit in its installer's directory, off `PATH`.
    let Some(path) = crate::probe::resolve_executable(std::slice::from_ref(program)).or_else(|| {
        let candidate = std::path::Path::new(program);
        candidate.is_absolute().then(|| candidate.to_path_buf())
    }) else {
        return Err(MutationFailure::Failed(format!(
            "{description}: {program} was not found"
        )));
    };
    let mut command: Command = process::command_for(&path);
    command.args(args).stdin(Stdio::null());
    let mut held = None;
    if ctx.output_mode.is_structured() {
        if collapse {
            let (reader, writer) = std::io::pipe().map_err(failed)?;
            command.stdout(writer.try_clone().map_err(failed)?).stderr(writer);
            held = Some(reader);
        } else {
            command.stdout(std::io::stderr()).stderr(Stdio::inherit());
        }
        // With no terminal involved, its own group lets a timeout stop what `curl | bash`
        // started. In human mode it stays in the terminal's group: installers prompt on
        // `/dev/tty`, and Ctrl-C reaches the whole group.
        // shortcut: a human-mode `--timeout` stops only the shell; walk the process tree
        // if human runs with a timeout leave installers behind.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
    } else if collapse {
        // One pipe for both streams keeps the output in the order it was written.
        let (reader, writer) = std::io::pipe().map_err(failed)?;
        command.stdout(writer.try_clone().map_err(failed)?).stderr(writer);
        held = Some(reader);
    } else {
        command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    }
    let spawned = command.spawn();
    // The command holds the pipe's write ends; the reader sees EOF only once it is gone.
    drop(command);
    let mut child = spawned.map_err(failed)?;
    process::track(child.id());
    let structured = ctx.output_mode.is_structured();
    let output = held.map(|reader| {
        if structured {
            stream_mutation_output(reader)
        } else {
            process::read_in_background(Some(Box::new(reader)))
        }
    });
    let mut result = wait_for_mutation(ctx, &mut child, description);
    process::untrack(child.id());
    if let Some(output) = output {
        let bytes = output.recv_timeout(process::READER_GRACE).unwrap_or_default();
        if result.is_err() && !structured {
            let _ = std::io::stderr().write_all(&bytes);
        }
        if let Err(MutationFailure::Failed(reason)) = &mut result {
            let detail = diagnostic_tail(&bytes);
            if !detail.is_empty() {
                reason.push_str(": ");
                reason.push_str(&detail);
            }
        }
    }
    result
}

/// Preserve live stderr while keeping only a bounded tail for the per-agent failure.
fn stream_mutation_output(mut reader: std::io::PipeReader) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut tail = Vec::new();
        let mut buffer = [0; 4096];
        while let Ok(n) = reader.read(&mut buffer) {
            if n == 0 {
                break;
            }
            let _ = std::io::stderr().write_all(&buffer[..n]);
            tail.extend_from_slice(&buffer[..n]);
            if tail.len() > 4096 {
                tail.drain(..tail.len() - 4096);
            }
        }
        let _ = sender.send(tail);
    });
    receiver
}

pub(crate) fn diagnostic_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(4096)..]);
    // Strip ANSI CSI sequences and control characters; keep a short readable tail.
    let mut clean = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else if !c.is_control() || matches!(c, '\n' | '\r' | '\t') {
            clean.push(c);
        }
    }
    let tail: String = clean
        .chars()
        .rev()
        .take(1024)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    tail.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn wait_for_mutation(ctx: &Context, child: &mut Child, description: &str) -> Result<(), MutationFailure> {
    let deadline = ctx.deadline();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => Ok(()),
                    Some(code) => Err(MutationFailure::Failed(format!("{description} with exit code {code}"))),
                    None => Err(MutationFailure::Failed(format!(
                        "{description}: terminated by a signal"
                    ))),
                };
            }
            Ok(None) => {}
            Err(error) => return Err(MutationFailure::Failed(format!("{description}: {error}"))),
        }
        if ctx.is_cancelled() {
            process::kill_tree(child.id());
            let _ = child.wait();
            return Err(MutationFailure::Cancelled);
        }
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            process::kill_tree(child.id());
            let _ = child.wait();
            ctx.mark_deadline_hit();
            return Err(MutationFailure::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// After `bun add -g`, trust packages whose lifecycle scripts Bun blocked.
pub fn trust_bun_packages(ctx: &Context, packages: &[String]) -> Result<(), MutationFailure> {
    let Some(bun) = process::which("bun") else {
        return Ok(());
    };
    let Ok(output) = process::run_captured(&bun, ["pm", "-g", "untrusted"], Some(probe_budget(ctx))) else {
        return Err(MutationFailure::Failed("bun trust inspection failed".into()));
    };
    if output.code != Some(0) {
        return Err(MutationFailure::Failed(format!(
            "bun trust inspection failed with exit code {}",
            output.code.unwrap_or(-1)
        )));
    }
    let untrusted: Vec<String> = output
        .stdout
        .lines()
        .filter_map(|line| {
            let line = line.replace('\\', "/");
            let rest = line.strip_prefix("./node_modules/")?;
            Some(rest.split(" @").next()?.to_owned())
        })
        .collect();
    let blocked: Vec<String> = packages
        .iter()
        .filter(|package| untrusted.contains(package))
        .cloned()
        .collect();
    if blocked.is_empty() {
        return Ok(());
    }
    let mut argv = owned(&["bun", "pm", "-g", "trust"]);
    argv.extend(blocked);
    run_mutation(ctx, &argv, "bun trust failed")
}

/// v1 `getAdoptableExistingInstallMethod`: the catalog method an untracked executable
/// can be attributed to, from its path or from a single installer-only method.
pub fn adoptable_method(
    agent: &Agent,
    methods: &[InstallMethod],
    binary_path: Option<&std::path::Path>,
) -> Option<InstallMethod> {
    if let Some(path) = binary_path
        && let Some(method) = methods.iter().find(|method| method.kind == Provider::Script)
        && from_official_installer(agent, path)
    {
        return Some(method.clone());
    }
    if let Some(path) = binary_path {
        let normalized = path.to_string_lossy().replace('\\', "/");
        let inferred = if normalized.contains("/.bun/bin/") || normalized.contains("/.bun/install/global/") {
            Some(Provider::Bun)
        } else if !normalized.contains("/node_modules/.bin/")
            && [
                "/lib/node_modules/",
                "/AppData/Roaming/npm/",
                "/.nvm/versions/node/",
                "/.fnm/node-versions/",
                "/.volta/tools/image/node/",
            ]
            .iter()
            .any(|segment| normalized.contains(segment))
        {
            Some(Provider::Npm)
        } else {
            None
        };
        if let Some(kind) = inferred
            && let Some(method) = methods.iter().find(|method| method.kind == kind)
        {
            return Some(method.clone());
        }
    }
    match methods {
        [only] if !only.kind.is_managed() => Some(only.clone()),
        _ => None,
    }
}

/// Whether `path` is the executable the agent's official installer leaves in its
/// directory. Several installers link it there from a versioned directory, so the
/// targets are compared.
fn from_official_installer(agent: &Agent, path: &std::path::Path) -> bool {
    let dirs = agent.installer_dirs();
    let target = crate::probe::real_path(path);
    crate::probe::lookup_names(agent)
        .iter()
        .any(|name| process::find_in(name, &dirs).is_some_and(|found| crate::probe::real_path(&found) == target))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_bindings_target_the_install_command() {
        let claude = crate::catalog::find("claude").unwrap();
        let bindings: Vec<Binding> = claude
            .install_methods()
            .iter()
            .filter_map(|method| Binding::from_method(claude, method))
            .collect();
        let script = bindings
            .iter()
            .find(|binding| binding.provider == Provider::Script)
            .unwrap();
        assert_eq!(script.target.binary_name.as_deref(), Some("claude"));
        assert!(script.target.id.contains("install"));
        let npm = bindings
            .iter()
            .find(|binding| binding.provider == Provider::Npm)
            .unwrap();
        assert_eq!(npm.target.id, "@anthropic-ai/claude-code");
    }

    #[test]
    fn adoption_follows_the_executable_path() {
        let claude = crate::catalog::find("claude").unwrap();
        let methods = claude.install_methods();
        let path = std::path::Path::new("/Users/a/.bun/install/global/node_modules/@anthropic-ai/claude-code/cli.js");
        assert_eq!(
            adoptable_method(claude, &methods, Some(path)).unwrap().kind,
            Provider::Bun
        );
        assert!(adoptable_method(claude, &methods, Some(std::path::Path::new("/usr/local/bin/claude"))).is_none());
    }
}
