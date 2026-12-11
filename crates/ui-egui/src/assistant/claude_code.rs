//! The "Claude Code" engine: the person's own Claude Code, signed in with their own Claude account,
//! answers in the pane.
//!
//! Each message runs `claude -p` (Claude Code's non-interactive mode) with every built-in tool
//! turned off and one MCP server: this same program started with [`BRIDGE_FLAG`]. That bridge is a
//! small stdio MCP server whose tools are the assistant's own; each call goes back over loopback,
//! with a one-time token, to the window that started the turn, which runs it like any other tool
//! call of the assistant (the allowlist, the refused commands and the agent folders apply). A
//! follow-up message resumes the same Claude Code session, so the conversation carries on.
//!
//! Claude Code runs in the app's settings folder, not in a project, so no project's instructions or
//! files come into it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value as Json, json};

/// The argument that starts this program as the assistant's MCP bridge instead of the app.
pub const BRIDGE_FLAG: &str = "--assistant-bridge";
const ADDR_VAR: &str = "CRAFT_ASSISTANT_ADDR";
const TOKEN_VAR: &str = "CRAFT_ASSISTANT_TOKEN";

/// Claude Code's command: the first `claude` on `PATH`, or where its installers put it.
pub fn find_claude() -> Option<PathBuf> {
    let name = if cfg!(windows) { "claude.exe" } else { "claude" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = Path::new(&home);
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".claude").join("local"));
    }
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// Leaves out the variables a Claude Code session sets for the programs it starts, so a `claude`
/// started from here is the person's own, not a child of a session that happened to start the app.
fn clean_env(cmd: &mut Command) {
    for (name, _) in std::env::vars_os() {
        let Some(n) = name.to_str() else { continue };
        let session = matches!(
            n,
            "CLAUDECODE" | "CLAUDE_PID" | "CLAUDE_EFFORT" | "CLAUDE_AGENT_SDK_VERSION" | "CLAUDE_CODE_ENTRYPOINT" | "CLAUDE_CODE_EXECPATH"
        ) || n.starts_with("CLAUDE_CODE_SESSION")
            || n.starts_with("CLAUDE_CODE_CHILD")
            || n.starts_with("CLAUDE_CODE_MESSAGING");
        if session {
            cmd.env_remove(&name);
        }
    }
}

/// Who Claude Code is signed in as, on this computer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Account {
    pub signed_in: bool,
    pub email: Option<String>,
    pub organization: Option<String>,
    /// The Claude plan, e.g. "team" or "max".
    pub plan: Option<String>,
}

impl Account {
    /// One line for the settings menu: the account, its organization and plan.
    pub fn describe(&self) -> String {
        let mut s = self.email.clone().unwrap_or_else(|| tl!("your Claude account").to_owned());
        let plan = |p: &String| crate::i18n::fmt(tl!("{plan} plan"), &[("plan", p)]);
        let extra: Vec<String> = [self.organization.clone(), self.plan.as_ref().map(plan)].into_iter().flatten().collect();
        if !extra.is_empty() {
            s = format!("{s} ({})", extra.join(", "));
        }
        s
    }
}

/// Reads `claude auth status --json`.
pub fn parse_account(text: &str) -> Result<Account, String> {
    let v: Json = serde_json::from_str(text.trim()).map_err(|_| tl!("Claude Code didn't say whether it is signed in.").to_owned())?;
    let s = |k: &str| v[k].as_str().filter(|x| !x.is_empty()).map(str::to_string);
    Ok(Account { signed_in: v["loggedIn"].as_bool().unwrap_or(false), email: s("email"), organization: s("orgName"), plan: s("subscriptionType") })
}

/// Asks Claude Code who it is signed in as, on its own thread.
pub fn check_account(claude: &Path, ctx: &egui::Context) -> Receiver<Result<Account, String>> {
    let (tx, rx) = channel();
    let claude = claude.to_path_buf();
    let (ctx, lang) = (ctx.clone(), crate::i18n::current());
    let job = move || {
        crate::i18n::apply_language(lang);
        let mut cmd = super::auth::command(&claude);
        cmd.args(["auth", "status", "--json"]).stdin(Stdio::null());
        clean_env(&mut cmd);
        let r = cmd.output().map_err(|e| couldnt_start(&e)).and_then(|o| parse_account(&String::from_utf8_lossy(&o.stdout)));
        let _ = tx.send(r);
        ctx.request_repaint();
    };
    if let Err(e) = std::thread::Builder::new().name("assistant-claude-account".into()).spawn(job) {
        let (tx, rx2) = channel();
        let _ = tx.send(Err(crate::i18n::fmt(tl!("Couldn't check the sign-in: {error}"), &[("error", &e.to_string())])));
        return rx2;
    }
    rx
}

/// What a sign-in reports.
pub enum SignIn {
    /// The page to sign in on; Claude Code opens it in the browser itself.
    Url(String),
    /// Claude Code finished: signed in, or why not.
    Done(Result<(), String>),
}

/// A sign-in in progress: `claude auth login`, with the person's own Claude account.
pub struct SignInJob {
    pub events: Receiver<SignIn>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child: Arc<Mutex<Child>>,
}

impl SignInJob {
    /// Passes the code the sign-in page shows, when Claude Code asks for it.
    pub fn send_code(&self, code: &str) -> bool {
        let Ok(mut guard) = self.stdin.lock() else { return false };
        match guard.as_mut() {
            Some(stdin) => stdin.write_all(format!("{}\n", code.trim()).as_bytes()).and_then(|_| stdin.flush()).is_ok(),
            None => false,
        }
    }

    pub fn cancel(&self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
        }
    }
}

/// Starts `claude auth login`: Claude Code opens the Claude sign-in page in the browser; the
/// person signs in with their own account and comes back.
pub fn sign_in(claude: &Path, ctx: &egui::Context) -> Result<SignInJob, String> {
    let mut cmd = super::auth::command(claude);
    cmd.args(["auth", "login", "--claudeai"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    clean_env(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| couldnt_start(&e))?;
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let child = Arc::new(Mutex::new(child));
    let (tx, rx) = channel();
    let (waiter, ctx, lang) = (child.clone(), ctx.clone(), crate::i18n::current());
    let job = move || {
        crate::i18n::apply_language(lang);
        // The link comes on its own line of standard output.
        let mut last = String::new();
        if let Some(out) = stdout {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let l = line.trim();
                if let Some(i) = l.find("https://") {
                    let _ = tx.send(SignIn::Url(l[i..].split_whitespace().next().unwrap_or("").to_string()));
                    ctx.request_repaint();
                } else if !l.is_empty() {
                    last = l.to_string();
                }
            }
        }
        let mut err = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut err);
        }
        let status = loop {
            match waiter.lock().map(|mut c| c.try_wait()) {
                Ok(Ok(Some(s))) => break Some(s),
                Ok(Ok(None)) => std::thread::sleep(Duration::from_millis(100)),
                _ => break None,
            }
        };
        let why = err.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string).unwrap_or(last);
        let r = match status {
            Some(s) if s.success() => Ok(()),
            _ if why.is_empty() => Err(tl!("The sign-in didn't finish.").to_owned()),
            _ => Err(crate::i18n::fmt(tl!("The sign-in didn't finish: {why}"), &[("why", &why)])),
        };
        let _ = tx.send(SignIn::Done(r));
        ctx.request_repaint();
    };
    std::thread::Builder::new()
        .name("assistant-claude-sign-in".into())
        .spawn(job)
        .map_err(|e| crate::i18n::fmt(tl!("Couldn't start the sign-in: {error}"), &[("error", &e.to_string())]))?;
    Ok(SignInJob { events: rx, stdin, child })
}

/// Signs Claude Code out on this computer, so someone else can sign in.
pub fn sign_out(claude: &Path) -> Result<(), String> {
    let mut cmd = super::auth::command(claude);
    cmd.args(["auth", "logout"]).stdin(Stdio::null());
    clean_env(&mut cmd);
    let o = cmd.output().map_err(|e| couldnt_start(&e))?;
    if o.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&o.stderr).trim().to_string()) }
}

/// "Couldn't start Claude Code", with why.
fn couldnt_start(e: &std::io::Error) -> String {
    crate::i18n::fmt(tl!("Couldn't start Claude Code: {error}"), &[("error", &e.to_string())])
}

/// Runs one of the assistant's tools in the window: its output, and whether it worked.
pub type ToolRunner = Arc<dyn Fn(&str, &Json) -> (String, bool) + Send + Sync>;

/// What a turn reports while it runs.
pub enum Out {
    /// A reply to show.
    Text(String),
}

/// One message to Claude Code.
pub struct Turn {
    pub claude: PathBuf,
    pub prompt: String,
    /// Attached files, as content blocks that go before the message.
    pub attachments: Vec<Json>,
    pub model: String,
    pub effort: String,
    /// The session to carry on, from the last turn.
    pub session: Option<String>,
    /// The MCP server's name, which Claude Code shows the tools under (`mcp__<server>__<tool>`).
    pub server: &'static str,
    pub system: &'static str,
    /// The tools, in the Messages API's form (`name`, `description`, `input_schema`).
    pub tools: Json,
    /// Where Claude Code runs; the settings folder.
    pub cwd: Option<PathBuf>,
    pub stop: Arc<AtomicBool>,
}

/// Runs one turn: the session to resume next time, or why it failed.
pub fn run_turn(turn: Turn, runner: ToolRunner, emit: &dyn Fn(Out)) -> Result<Option<String>, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| crate::i18n::fmt(tl!("Couldn't open the assistant's bridge: {error}"), &[("error", &e.to_string())]))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let token = random_token();
    let finished = Arc::new(AtomicBool::new(false));
    let server = serve(listener, token.clone(), turn.tools.clone(), runner, finished.clone());

    let exe = std::env::current_exe()
        .map_err(|e| crate::i18n::fmt(tl!("Couldn't find this program to start the bridge: {error}"), &[("error", &e.to_string())]))?;
    let config = json!({"mcpServers": {turn.server: {
        "command": exe,
        "args": [BRIDGE_FLAG],
        "env": {ADDR_VAR: addr.to_string(), TOKEN_VAR: token},
    }}});
    // The configuration holds the token: a file only its owner can read, removed after the turn.
    let config_path = std::env::temp_dir().join(format!("craft-assistant-{}-{}.json", std::process::id(), &random_token()[..12]));
    super::write_private(&config_path, &config.to_string())
        .map_err(|e| crate::i18n::fmt(tl!("Couldn't write the bridge's settings: {error}"), &[("error", &e.to_string())]))?;

    let result = run_claude(&turn, &config_path, emit);
    finished.store(true, Ordering::SeqCst);
    let _ = std::fs::remove_file(&config_path);
    if let Some(h) = server {
        let _ = h.join();
    }
    result
}

fn run_claude(turn: &Turn, config: &Path, emit: &dyn Fn(Out)) -> Result<Option<String>, String> {
    let mut cmd = super::auth::command(&turn.claude);
    clean_env(&mut cmd);
    cmd.args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--strict-mcp-config", "--tools", ""])
        .arg("--mcp-config")
        .arg(config)
        .arg("--allowedTools")
        .arg(format!("mcp__{}", turn.server))
        .arg("--append-system-prompt")
        .arg(turn.system)
        .arg("--model")
        .arg(&turn.model)
        .arg("--effort")
        .arg(&turn.effort);
    if let Some(s) = &turn.session {
        cmd.arg("--resume").arg(s);
    }
    if let Some(dir) = &turn.cwd {
        let _ = std::fs::create_dir_all(dir);
        cmd.current_dir(dir);
    }
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| couldnt_start(&e))?;
    // The message goes in on standard input, with its attachments, as one user message; closing
    // standard input ends the turn's input.
    if let Some(mut stdin) = child.stdin.take() {
        let mut content = turn.attachments.clone();
        if !turn.prompt.trim().is_empty() {
            content.push(json!({"type": "text", "text": turn.prompt}));
        }
        let message = json!({"type": "user", "message": {"role": "user", "content": content}});
        let _ = writeln!(stdin, "{message}");
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take().and_then(|mut e| {
        std::thread::Builder::new()
            .name("assistant-claude-stderr".into())
            .spawn(move || {
                let mut s = String::new();
                let _ = e.read_to_string(&mut s);
                s
            })
            .ok()
    });
    let child = Arc::new(Mutex::new(child));
    let running = Arc::new(AtomicBool::new(true));
    // Stop: end Claude Code; what it already did stays done (and can be undone).
    let watcher = {
        let (child, running, stop) = (child.clone(), running.clone(), turn.stop.clone());
        std::thread::Builder::new()
            .name("assistant-claude-stop".into())
            .spawn(move || {
                while running.load(Ordering::SeqCst) {
                    if stop.load(Ordering::SeqCst) {
                        if let Ok(mut c) = child.lock() {
                            let _ = c.kill();
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .ok()
    };

    let mut session = turn.session.clone();
    let mut failure = None;
    if let Some(out) = stdout {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let Ok(ev) = serde_json::from_str::<Json>(&line) else { continue };
            if let Some(id) = ev["session_id"].as_str() {
                session = Some(id.to_string());
            }
            match ev["type"].as_str().unwrap_or("") {
                "assistant" => {
                    for b in ev["message"]["content"].as_array().into_iter().flatten() {
                        if b["type"] == "text"
                            && let Some(t) = b["text"].as_str()
                            && !t.trim().is_empty()
                        {
                            emit(Out::Text(t.trim().to_string()));
                        }
                    }
                }
                "result" if ev["is_error"].as_bool().unwrap_or(false) => {
                    let why = ev["result"].as_str().or(ev["subtype"].as_str()).unwrap_or(tl!("Claude Code stopped with an error."));
                    failure = Some(why.to_string());
                }
                _ => {}
            }
        }
    }
    running.store(false, Ordering::SeqCst);
    if let Some(w) = watcher {
        let _ = w.join();
    }
    let status = child.lock().map_err(|_| tl!("Claude Code's process was lost.").to_owned())?.wait().map_err(|e| e.to_string())?;
    let err_text = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    if turn.stop.load(Ordering::SeqCst) {
        return Err(tl!("Stopped.").to_owned());
    }
    if let Some(f) = failure {
        return Err(crate::i18n::fmt(tl!("Claude Code: {error}"), &[("error", &f)]));
    }
    if !status.success() {
        let last = err_text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(tl!("it stopped without saying why"));
        return Err(crate::i18n::fmt(
            tl!("Claude Code didn't finish: {why}. Is it signed in? The assistant's pane checks the sign-in again."),
            &[("why", last)],
        ));
    }
    Ok(session)
}

/// Answers the bridge's requests until the turn ends.
fn serve(listener: TcpListener, token: String, tools: Json, runner: ToolRunner, finished: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("assistant-bridge-server".into())
        .spawn(move || {
            while !finished.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (token, tools, runner) = (token.clone(), tools.clone(), runner.clone());
                        let _ =
                            std::thread::Builder::new().name("assistant-bridge-call".into()).spawn(move || answer(stream, &token, &tools, &runner));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => break,
                }
            }
        })
        .ok()
}

/// One request from the bridge: `{token, list: true}` or `{token, tool, input}`.
fn answer(stream: TcpStream, token: &str, tools: &Json, runner: &ToolRunner) {
    let _ = stream.set_nonblocking(false);
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let req: Json = serde_json::from_str(&line).unwrap_or(Json::Null);
    let reply = if req["token"].as_str() != Some(token) {
        json!({"ok": false, "text": "refused"})
    } else if req["list"].as_bool() == Some(true) {
        json!({"tools": tools})
    } else {
        let (text, ok) = runner(req["tool"].as_str().unwrap_or(""), &req["input"]);
        json!({"ok": ok, "text": text})
    };
    let mut stream = stream;
    let _ = writeln!(stream, "{reply}");
}

/// A token nobody else on the machine can guess, from the standard library's randomly keyed hasher.
fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    (0..4u64)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(i);
            h.write_u32(std::process::id());
            format!("{:016x}", h.finish())
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The bridge: this program as Claude Code's MCP server
// ---------------------------------------------------------------------------------------------

/// Runs the bridge on standard input and output until Claude Code closes it; the exit code.
pub fn run_bridge() -> i32 {
    let (Ok(addr), Ok(token)) = (std::env::var(ADDR_VAR), std::env::var(TOKEN_VAR)) else {
        eprintln!("{BRIDGE_FLAG} is started by the AI Assistant, not by hand.");
        return 2;
    };
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let Ok(msg) = serde_json::from_str::<Json>(&line) else { continue };
        let Some(id) = msg.get("id").cloned() else { continue }; // a notification: nothing to answer
        let params = &msg["params"];
        let reply = match msg["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "craft-assistant", "version": env!("CARGO_PKG_VERSION")},
            })),
            "ping" => Ok(json!({})),
            "tools/list" => ask(&addr, &json!({"token": token, "list": true}))
                .map(|r| {
                    let tools: Vec<Json> = r["tools"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|t| json!({"name": t["name"], "description": t["description"], "inputSchema": t["input_schema"]}))
                        .collect();
                    json!({"tools": tools})
                })
                .map_err(|e| (-32603, e)),
            "tools/call" => {
                let input = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match ask(&addr, &json!({"token": token, "tool": params["name"], "input": input})) {
                    Ok(r) => Ok(json!({
                        "content": [{"type": "text", "text": r["text"].as_str().unwrap_or("")}],
                        "isError": !r["ok"].as_bool().unwrap_or(false),
                    })),
                    Err(e) => Ok(json!({"content": [{"type": "text", "text": e}], "isError": true})),
                }
            }
            other => Err((-32601, format!("unknown method {other}"))),
        };
        let out = match reply {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        };
        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
    0
}

/// One request to the window that started the turn.
fn ask(addr: &str, req: &Json) -> Result<Json, String> {
    let mut s = TcpStream::connect(addr).map_err(|_| "The app's window is no longer listening.".to_string())?;
    writeln!(s, "{req}").map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|_| "The app's window gave no answer.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `claude auth status --json` reads as signed in or not, and the account line names the
    /// email, organization and plan it gave.
    #[test]
    fn the_sign_in_status_is_read() {
        let a = parse_account(r#"{"loggedIn": true, "email": "a@b.c", "orgName": "Org", "subscriptionType": "team"}"#).unwrap_or_default();
        assert!(a.signed_in);
        let line = a.describe();
        assert!(["a@b.c", "Org", "team"].iter().all(|part| line.contains(part)), "{line}");
        let none = parse_account(r#"{"loggedIn": false}"#).unwrap_or_default();
        assert!(!none.signed_in);
        assert!(parse_account("not json").is_err());
    }
}
