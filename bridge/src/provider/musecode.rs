//! The provider that asks the locally installed, unmodified Muse Code CLI — signed in with the
//! user's own account — and streams the answer back. The bridge never touches credentials
//! (ADR 0024; the same principle as ADR 0005 for Claude Code).
//!
//! # UNVERIFIED — read this before trusting this file
//!
//! Muse Code was **not** verified live when this skeleton was written (2026-12-11). The VM
//! used for writing it could not reach `dev.meta.ai` / `api.meta.ai` (egress proxy, HTTP 403),
//! so no `muse` binary was installed, `muse --help` / `muse exec --help` were never run, and
//! no empty-directory test was done. Everything below that describes the CLI comes from
//! secondary sources (a guide quoting the help of Muse Code 1.4.25, 2026-12-04) and is marked
//! `UNVERIFIED` where it matters. Do not present this provider as verified until the checks in
//! ADR 0024 §「未確認」 are done on a real install, on the machine that runs the bridge.
//!
//! The two things most likely to be wrong, and what to change when they are checked:
//!
//! 1. **How the system prompt is passed.** No `--system-prompt` flag (or equivalent) was found
//!    in the secondary help summary. This skeleton therefore passes the system prompt by
//!    prepending it to the question text (`build_prompt`): the CLI is given one prompt,
//!    `system + "\n\n" + flat question`. If a real install shows a system-prompt flag, a
//!    prompt file with a system section, or a settings file that carries it, replace
//!    `build_prompt` with that and delete this note — the rest of the provider (process
//!    handling, JSONL reading, error kinds) does not depend on how the prompt is built.
//! 2. **The JSONL event shape.** The secondary source says `muse exec --json` prints JSONL
//!    events and a `run.usage` line before each run ends, but the shape of a text event was
//!    not verified. `extract_text` therefore accepts several plausible shapes (see its docs)
//!    and ignores lines it cannot read, exactly as the Claude Code provider ignores lines
//!    that are not events. When the real shape is known, narrow `extract_text` to it and
//!    delete the shapes that do not occur.
//!
//! What this skeleton *does* fix, following ADR 0024:
//!
//! - Only the unmodified `muse` binary is started, with the user's own login (browser
//!   sign-in or API key, done by the user on their own machine). The bridge never sees or
//!   stores any credential, and it never extracts a Muse Code subscription credential to
//!   call the Model API directly. The Model API is out of scope for this provider.
//! - No tools in the first stage (ADR 0024 §4). No tool flag is passed, and the
//!   approval/sandbox-disabling flags (`--yolo`, `--disable-approval`, anything that turns
//!   the sandbox off) are never passed. The CLI runs in an empty private working directory
//!   (as the Claude Code provider does), so it never picks up a project's files.
//! - Contributor mode is not set by the bridge at all: no `--contributor-mode` flag and no
//!   environment variable. Its default on the machine that runs the bridge must be checked
//!   before any diary text is sent (secondary sources claim subscriptions default to ON;
//!   unverified). See `CONTRIBUTOR_MODE_NOTE`.
//! - Warm start is not implemented (ADR 0024 §5): `muse exec` is one question per process,
//!   and `prepare` is the provider default (does nothing).

use super::{AskError, AskFuture, Provider, Request, Sink};
use serde::Deserialize;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio_util::sync::CancellationToken;

/// Why Contributor mode is left alone by the bridge (ADR 0024 §7).
///
/// Secondary sources say a Muse Code subscription defaults to Contributor mode ON (more
/// usage in exchange for letting Meta train on the content), set per computer and
/// overridable per run. That is UNVERIFIED. The bridge must not silently pick a value
/// here: the owner checks the default on their own machine and turns it off if they do
/// not want diary text used for training, before this provider is used for a real note.
pub const CONTRIBUTOR_MODE_NOTE: &str =
    "Contributor mode is not set by the bridge; check its default on this machine before sending diary text.";

/// The longest line of CLI output the bridge accepts.
const MAX_LINE: usize = 4 * 1024 * 1024;

/// One JSONL event the CLI prints (`muse exec --json`).
///
/// UNVERIFIED shape: only the fields the bridge reads are modelled, and every field is
/// optional so an unknown event shape is ignored instead of failing the answer.
#[derive(Deserialize, Default)]
struct Event {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    result: String,
    #[serde(default)]
    subtype: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    event: InnerEvent,
    #[serde(default)]
    message: Message,
    #[serde(default)]
    content: serde_json::Value,
}

/// The nested part of an event, for the Claude-Code-like shape.
#[derive(Deserialize, Default)]
struct InnerEvent {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    delta: Delta,
}

#[derive(Deserialize, Default)]
struct Delta {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
}

/// The `message.content` part, for the Claude-Code-like shape.
#[derive(Deserialize, Default)]
struct Message {
    #[serde(default, deserialize_with = "blocks")]
    content: Vec<Block>,
}

#[derive(Deserialize, Default)]
struct Block {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
}

fn blocks<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Block>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or_default())
}

/// The text of one JSONL line, if the line is a text event in a shape this skeleton knows.
///
/// UNVERIFIED: the real shape of a `muse exec --json` text event was not checked on a real
/// binary. The shapes accepted here, in order:
/// 1. Claude-Code-like: `{"type":"stream_event","event":{"type":"content_block_delta",
///    "delta":{"type":"text_delta","text":"..."}}}`
/// 2. Flat: `{"type":"text","text":"..."}`
/// 3. Message blocks: `{"type":"message","content":[{"type":"text","text":"..."}]}` (also
///    under `message.content`, and `{"type":"assistant",...}` with the same content)
/// 4. `run.usage` and any other event kind: no text (returns `None`).
/// Anything else is ignored, as with the Claude Code provider. When the real shape is
/// known, keep only that shape.
pub fn extract_text(line: &str) -> Option<String> {
    let ev: Event = serde_json::from_str(line).ok()?;
    if ev.kind == "stream_event"
        && ev.event.kind == "content_block_delta"
        && ev.event.delta.kind == "text_delta"
        && !ev.event.delta.text.is_empty()
    {
        return Some(ev.event.delta.text);
    }
    if ev.kind == "text" && !ev.text.is_empty() {
        return Some(ev.text);
    }
    // Message blocks, either at the top level (`"content": [...]`) or under `message`.
    if let Some(text) = blocks_text(&ev.content) {
        return Some(text);
    }
    if !ev.message.content.is_empty() {
        let joined: String = ev.message.content.iter().filter(|b| b.kind == "text").map(|b| b.text.as_str()).collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

/// Concatenated `text` of the `{"type":"text","text":...}` blocks in a value that is
/// either a `[...]` array of blocks or a `{"content":[...]}` object.
fn blocks_text(value: &serde_json::Value) -> Option<String> {
    let blocks = match value {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(_) => value.get("content")?.as_array()?,
        _ => return None,
    };
    let mut out = String::new();
    for b in blocks {
        if b.get("type").and_then(|t| t.as_str()) == Some("text") {
            if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                out.push_str(t);
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// The error of a `result` event, if the line is one: `result` first, else `subtype`.
pub fn result_error(line: &str) -> Option<String> {
    let ev: Event = serde_json::from_str(line).ok()?;
    if ev.kind == "result" && ev.is_error {
        let e = if ev.result.is_empty() { ev.subtype } else { ev.result };
        if e.is_empty() { None } else { Some(e) }
    } else {
        None
    }
}

/// Stops everything the AI started. The CLI runs in its own process group, and the commands
/// it starts are in that group; when the answer ends any way but normally, the whole group is
/// killed. A normal end disarms it: the group's id could be given to another process by then.
/// (Same shape as the Claude Code provider, ADR 0022 T6.)
struct Group {
    #[cfg(unix)]
    pgid: Option<i32>,
}

impl Group {
    fn of(child: &tokio::process::Child) -> Group {
        #[cfg(unix)]
        {
            Group { pgid: child.id().map(|p| p as i32) }
        }
        #[cfg(not(unix))]
        {
            let _ = child;
            Group {}
        }
    }

    fn disarm_if(&mut self, normal: bool) {
        #[cfg(unix)]
        if normal {
            self.pgid = None;
        }
        #[cfg(not(unix))]
        let _ = normal;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(p) = self.pgid {
            // SAFETY: kill(2) with a negative pid signals the group; no memory is involved. A group
            // that is already gone only returns an error, which is the wanted state.
            unsafe {
                libc::kill(-p, libc::SIGKILL);
            }
        }
    }
}

pub struct Runner {
    pub executable: String,
    pub model: String,
    work_dir: PathBuf,
    /// Tell the AI the date, zone and OS (ADR 0022).
    environment: bool,
    /// The owner's standing instructions (trimmed; empty for none), added to the system prompt.
    instructions: String,
}

impl Runner {
    /// Prepares an empty working directory so the CLI never picks up a project's files.
    pub fn new(executable: &str, model: &str) -> Result<Runner, String> {
        let dir = std::env::temp_dir().join(format!("spellink-bridge-{}-{:08x}", std::process::id(), rand::random::<u32>()));
        crate::util::create_private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Runner { executable: executable.to_string(), model: model.to_string(), work_dir: dir, environment: false, instructions: String::new() })
    }

    /// Applies the config's `ai` section (ADR 0022), except the tool rules: tools are not
    /// passed to Muse Code in the first stage (ADR 0024 §4), so there is no `rules` here.
    pub fn with_ai(mut self, environment: bool, instructions: String) -> Runner {
        self.environment = environment;
        self.instructions = instructions;
        self
    }

    /// The one prompt the CLI is given: the system prompt in front of the flat question.
    ///
    /// UNVERIFIED (see the module docs): no system-prompt flag was found in the secondary
    /// help summary, so the system prompt travels inside the prompt text. Replace this
    /// with the real mechanism (flag / prompt file / settings) once it is checked.
    pub fn build_prompt(system: &str, flat_question: &str) -> String {
        format!("{system}\n\n{flat_question}")
    }

    /// The arguments for `muse exec`, in order. The prompt is the first argument.
    /// UNVERIFIED against a real binary; from the secondary help summary:
    /// `muse exec "<prompt>" --json [--model <id>]`.
    /// Deliberately absent: any tool flag, `--yolo`, `--disable-approval`, and anything
    /// that turns the sandbox off (ADR 0024 §4).
    pub fn args(&self, prompt: &str) -> Vec<String> {
        let mut a = vec!["exec".to_string(), prompt.to_string(), "--json".to_string()];
        if !self.model.is_empty() {
            a.push("--model".into());
            a.push(self.model.clone());
        }
        a
    }

    /// The system prompt the CLI gets: what the bridge said, the date and the OS (ADR 0022),
    /// and the owner's standing instructions.
    async fn full_system(&self, system: &str, lang: &str) -> String {
        let mut system = system.to_string();
        if self.environment {
            let now = super::local_now().await;
            system = format!("{system}\n{}", super::environment_note(lang, &now, false));
        }
        if !self.instructions.is_empty() {
            system = format!("{system}\n{}", super::instructions_note(lang, &self.instructions));
        }
        system
    }

    /// Starts the CLI in its own process group, so the commands it starts can be stopped
    /// with it (ADR 0022 T6).
    fn start(&self, prompt: &str) -> std::io::Result<(tokio::process::Child, Group)> {
        let mut command = tokio::process::Command::new(&self.executable);
        #[cfg(unix)]
        command.process_group(0);
        let child = command
            .args(self.args(prompt))
            .current_dir(&self.work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // dropping the future (a cancelled or timed-out answer) must not leave the CLI running
            .kill_on_drop(true)
            .spawn()?;
        let group = Group::of(&child);
        Ok((child, group))
    }

    async fn run(&self, req: Request, sink: Sink, cancel: CancellationToken) -> Result<String, AskError> {
        let system = self.full_system(&req.system, &req.lang).await;
        let prompt = Self::build_prompt(&system, &req.flat());
        let (mut child, mut group) = self.start(&prompt).map_err(|e| AskError::Failed(format!("{}: {e}", self.executable)))?;
        (sink.activity)(false);
        let mut stderr = child.stderr.take().expect("piped");
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = (&mut stderr).take(1 << 20).read_to_end(&mut buf).await;
            buf
        });

        let mut answer = String::new();
        let mut result_err = String::new();
        let mut read_err: Option<String> = None;
        let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
        loop {
            let line = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = child.kill().await;
                    return Err(AskError::Cancelled(answer));
                }
                l = lines.next_line() => l,
            };
            let line = match line {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(e) => {
                    read_err = Some(e.to_string());
                    break;
                }
            };
            if line.len() > MAX_LINE {
                read_err = Some("a line of the CLI's output is too long".into());
                break;
            }
            if let Some(e) = result_error(&line) {
                result_err = e;
            }
            if let Some(text) = extract_text(&line) {
                (sink.activity)(true);
                answer.push_str(&text);
                (sink.text)(&text);
            }
        }
        if let Some(e) = read_err {
            let _ = child.kill().await;
            return Err(AskError::Failed(format!("muse: {e}")));
        }
        let status = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                return Err(AskError::Cancelled(answer));
            }
            s = child.wait() => s,
        };
        if cancel.is_cancelled() {
            return Err(AskError::Cancelled(answer));
        }
        if !result_err.is_empty() {
            return Err(AskError::Failed(result_err));
        }
        group.disarm_if(status.as_ref().is_ok_and(|s| s.success()));
        match status {
            Ok(s) if s.success() => Ok(answer),
            Ok(s) => {
                let buf = stderr_task.await.unwrap_or_default();
                let text = String::from_utf8_lossy(&buf);
                let tail: String = {
                    let t: Vec<char> = text.chars().collect();
                    t[t.len().saturating_sub(2000)..].iter().collect()
                };
                Err(AskError::Failed(format!("muse: {s}: {}", tail.trim())))
            }
            Err(e) => Err(AskError::Failed(format!("muse: {e}"))),
        }
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.work_dir);
    }
}

impl Provider for Runner {
    /// What the settings screen shows as the destination.
    fn name(&self) -> String {
        "Muse Code".into()
    }

    fn ask<'a>(&'a self, r: Request, s: Sink, cancel: CancellationToken) -> AskFuture<'a> {
        Box::pin(self.run(r, s, cancel))
    }

    // `prepare` is the provider default (does nothing): ADR 0024 §5, `muse exec` is one
    // question per process and has no warm-start equivalent.
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn script(path: &std::path::Path, body: &str) -> String {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// Writes a script that prints the given JSONL lines and exits with `code`.
    fn fake_muse(dir: &std::path::Path, lines: &[&str], code: i32) -> String {
        let path = dir.join("muse");
        let mut body = String::from("#!/bin/sh\n");
        for l in lines {
            body.push_str(&format!("printf '%s\\n' '{l}'\n"));
        }
        body.push_str(&format!("exit {code}\n"));
        script(&path, &body)
    }

    /// Starting a script that was written a moment ago can fail with "Text file busy" (ETXTBSY);
    /// see the same helper in claudecode.rs. A start that failed this way never ran, so
    /// asking again is exact.
    async fn ask_script(r: &Runner, request: Request, sink: Sink, cancel: CancellationToken) -> Result<String, AskError> {
        for _ in 0..40 {
            match r.ask(request.clone(), sink.clone(), cancel.clone()).await {
                Err(AskError::Failed(m)) if m.contains("Text file busy") => tokio::time::sleep(Duration::from_millis(25)).await,
                other => return other,
            }
        }
        r.ask(request, sink, cancel).await
    }

    fn delta(text: &str) -> String {
        format!(r#"{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"{text}"}}}}}}"#)
    }

    fn req() -> Request {
        Request { system: "sys".into(), question: "q".into(), ..Default::default() }
    }

    fn sink_collecting() -> (Sink, Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<bool>>>) {
        let texts = Arc::new(Mutex::new(Vec::new()));
        let signs = Arc::new(Mutex::new(Vec::new()));
        let (t, s) = (texts.clone(), signs.clone());
        let sink = Sink { text: Arc::new(move |x| t.lock().unwrap().push(x.to_string())), activity: Arc::new(move |m| s.lock().unwrap().push(m)), tool: Arc::new(|_| {}) };
        (sink, texts, signs)
    }

    #[test]
    fn the_prompt_carries_the_system_prompt_in_front_of_the_question() {
        assert_eq!(Runner::build_prompt("sys", "q"), "sys\n\nq");
    }

    #[test]
    fn args_are_exec_json_and_model_and_never_disable_approvals_or_the_sandbox() {
        let r = Runner::new("muse", "muse-spark-1.3").unwrap();
        let a = r.args("prompt");
        assert_eq!(&a[0..3], ["exec", "prompt", "--json"]);
        assert!(a.contains(&"--model".to_string()) && a.contains(&"muse-spark-1.3".to_string()));
        for forbidden in ["--yolo", "--disable-approval", "--disable-sandbox", "--no-sandbox", "--tools", "--allowedTools"] {
            assert!(!a.iter().any(|x| x == forbidden), "{forbidden} must never be passed: {a:?}");
        }
        let no_model = Runner::new("muse", "").unwrap();
        assert!(!no_model.args("p").contains(&"--model".to_string()), "no --model when none is configured");
    }

    #[test]
    fn extract_text_accepts_the_shapes_a_real_cli_might_print_and_ignores_the_rest() {
        // Claude-Code-like shape.
        assert_eq!(extract_text(&delta("こん")), Some("こん".into()));
        // Flat shape.
        assert_eq!(extract_text(r#"{"type":"text","text":"hi"}"#), Some("hi".into()));
        // Message-blocks shape.
        assert_eq!(extract_text(r#"{"type":"message","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}"#), Some("ab".into()));
        // run.usage and other events carry no text.
        assert_eq!(extract_text(r#"{"type":"run.usage","usage":{"input":1}}"#), None);
        assert_eq!(extract_text(r#"{"type":"result","is_error":false}"#), None);
        assert_eq!(extract_text("not json at all"), None);
        assert_eq!(extract_text(r#"{"type":"text","text":""}"#), None);
    }

    #[test]
    fn result_error_reads_the_result_first_then_the_subtype() {
        assert_eq!(result_error(r#"{"type":"result","is_error":true,"result":"Not logged in"}"#), Some("Not logged in".into()));
        assert_eq!(result_error(r#"{"type":"result","is_error":true,"subtype":"auth"}"#), Some("auth".into()));
        assert_eq!(result_error(r#"{"type":"result","is_error":false,"result":"x"}"#), None);
        assert_eq!(result_error(r#"{"type":"stream_event"}"#), None);
    }

    #[tokio::test]
    async fn ask_streams_text_deltas() {
        let d = tempfile::tempdir().unwrap();
        let (d1, d2) = (delta("こん"), delta("にちは"));
        let exe = fake_muse(d.path(), &[&d1, r#"{"type":"run.usage","usage":{}}"#, &d2, r#"{"type":"result","is_error":false}"#], 0);
        let r = Runner::new(&exe, "muse-spark-1.3").unwrap();
        let (sink, texts, _) = sink_collecting();
        let answer = ask_script(&r, req(), sink, CancellationToken::new()).await.unwrap();
        assert_eq!(answer, "こんにちは");
        assert_eq!(texts.lock().unwrap().join("|"), "こん|にちは");
    }

    #[tokio::test]
    async fn ask_streams_the_flat_text_shape_too() {
        let d = tempfile::tempdir().unwrap();
        let exe = fake_muse(d.path(), &[r#"{"type":"text","text":"flat"}"#], 0);
        let r = Runner::new(&exe, "").unwrap();
        let answer = ask_script(&r, req(), Sink::silent(), CancellationToken::new()).await.unwrap();
        assert_eq!(answer, "flat");
    }

    #[tokio::test]
    async fn ask_reports_result_errors() {
        let d = tempfile::tempdir().unwrap();
        let exe = fake_muse(d.path(), &[r#"{"type":"result","is_error":true,"result":"Not logged in"}"#], 0);
        let r = Runner::new(&exe, "").unwrap();
        let got = ask_script(&r, req(), Sink::silent(), CancellationToken::new()).await;
        assert_eq!(got, Err(AskError::Failed("Not logged in".into())));
    }

    #[tokio::test]
    async fn ask_reports_a_non_zero_exit_with_what_the_cli_said() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("muse");
        let body = "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"text\",\"text\":\"partial\"}'\nprintf 'boom on stderr\\n' >&2\nexit 1\n";
        let exe = script(&path, body);
        let r = Runner::new(&exe, "").unwrap();
        let got = ask_script(&r, req(), Sink::silent(), CancellationToken::new()).await;
        assert!(matches!(got, Err(AskError::Failed(ref m)) if m.contains("muse:") && m.contains("boom on stderr")), "{got:?}");
    }

    #[tokio::test]
    async fn a_missing_cli_is_a_failure_that_names_it() {
        let r = Runner::new("/nonexistent/muse", "").unwrap();
        let got = r.ask(req(), Sink::silent(), CancellationToken::new()).await;
        assert!(matches!(got, Err(AskError::Failed(ref m)) if m.contains("/nonexistent/muse")), "{got:?}");
    }

    #[tokio::test]
    async fn ask_stops_quickly_when_cancelled_and_keeps_what_it_had() {
        let d = tempfile::tempdir().unwrap();
        let exe = script(&d.path().join("muse"), "#!/bin/sh\nsleep 30\n");
        let r = Runner::new(&exe, "").unwrap();
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            c2.cancel();
        });
        let start = std::time::Instant::now();
        let got = r.ask(req(), Sink::silent(), cancel).await;
        assert!(matches!(got, Err(AskError::Cancelled(_))), "{got:?}");
        assert!(start.elapsed() < Duration::from_secs(10), "cancel must stop the CLI, not wait for it");
    }

    #[tokio::test]
    async fn the_cli_is_started_with_the_arguments_the_bridge_relies_on() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("args.txt");
        let exe = script(
            &d.path().join("muse"),
            &format!("#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > {}\npwd >> {}\nprintf '%s\\n' '{{\"type\":\"result\",\"is_error\":false}}'\n", out.display(), out.display()),
        );
        let r = Runner::new(&exe, "muse-spark-1.3").unwrap();
        ask_script(&r, req(), Sink::silent(), CancellationToken::new()).await.unwrap();
        let got = std::fs::read_to_string(out).unwrap();
        assert!(got.contains("exec\n"), "{got}");
        assert!(got.contains("--json\n"), "{got}");
        assert!(got.contains("--model\nmuse-spark-1.3\n"), "{got}");
        // The system prompt travels inside the prompt argument, not as a flag (UNVERIFIED).
        assert!(got.contains("sys\n\nq"), "the prompt must carry system + question: {got}");
        // The CLI runs in an empty private working directory.
        assert!(got.contains("spellink-bridge-"), "{got}");
        for forbidden in ["--yolo", "--disable-approval", "--disable-sandbox", "--tools"] {
            assert!(!got.contains(forbidden), "{forbidden} must never be passed: {got}");
        }
    }

    #[tokio::test]
    async fn the_system_prompt_carries_the_environment_only_when_asked() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("args.txt");
        let exe = script(
            &d.path().join("muse"),
            &format!("#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > {}\nprintf '%s\\n' '{{\"type\":\"result\",\"is_error\":false}}'\n", out.display()),
        );
        let r = Runner::new(&exe, "").unwrap().with_ai(true, "私は大輔。敬語は不要。".into());
        ask_script(&r, req(), Sink::silent(), CancellationToken::new()).await.unwrap();
        let got = std::fs::read_to_string(out).unwrap();
        assert!(got.contains("現在の日時"), "{got}");
        assert!(got.contains("私は大輔。敬語は不要。"), "{got}");
        assert!(!got.contains("シェル"), "no tool is mentioned for Muse Code: {got}");
    }

    #[tokio::test]
    async fn it_is_a_provider_and_has_a_name() {
        let p: Box<dyn Provider> = Box::new(Runner::new("muse", "").unwrap());
        assert_eq!(p.name(), "Muse Code");
        // prepare() is the default: it does nothing and `ask` still works the same.
        p.prepare("sys".into(), "ja".into(), Arc::new(|_| {})).await;
        let d = tempfile::tempdir().unwrap();
        let exe = fake_muse(d.path(), &[&delta("ok")], 0);
        let r = Runner::new(&exe, "").unwrap();
        assert_eq!(ask_script(&r, req(), Sink::silent(), CancellationToken::new()).await.unwrap(), "ok");
    }
}
