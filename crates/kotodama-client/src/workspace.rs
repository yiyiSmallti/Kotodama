//! Optional desktop-side workspace tools. Shell commands are *not* sandboxed.
//! The root and the authority to offer writes or shell commands are local settings.
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kotodama_proto::app::{Event, Events};
use serde_json::{json, Value};

const APPROVAL: Duration = Duration::from_secs(30);
const OUTPUT: usize = 16 * 1024;
const MAX_FILE: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Workspace {
    root: PathBuf,
    write: bool,
    shell: bool,
    pub dry_run: bool,
    pub events: Events,
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .with_context(|| format!("missing string {key}"))
}

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Acquire),
        "workspace request cancelled"
    );
    Ok(())
}

fn read_text(path: &Path) -> Result<String> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_FILE,
        "expected regular UTF-8 file up to 2 MiB"
    );
    let mut text = String::new();
    fs::File::open(path)?
        .take(MAX_FILE + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_FILE && !text.contains('\0'),
        "binary or oversized file"
    );
    Ok(text)
}

fn capped(text: &str) -> (&str, bool) {
    let mut n = text.len().min(OUTPUT);
    while !text.is_char_boundary(n) {
        n -= 1;
    }
    (&text[..n], n < text.len())
}

impl Workspace {
    pub fn new(root: &Path, write: bool, shell: bool) -> Result<Self> {
        let root = root.canonicalize()?;
        ensure!(root.is_dir(), "workspace must be a directory");
        Ok(Self {
            root,
            write,
            shell,
            dry_run: false,
            events: Events::default(),
        })
    }

    pub fn names(&self) -> Vec<String> {
        let mut names = vec!["ls", "find", "grep", "read"];
        if self.write {
            names.extend(["write", "edit"]);
        }
        if self.shell {
            names.extend(["bash", "powershell"]);
        }
        names.into_iter().map(str::to_owned).collect()
    }

    fn resolve(&self, relative: &str, create: bool) -> Result<PathBuf> {
        let mut path = self.root.clone();
        let mut parts = Path::new(relative).components().peekable();
        while let Some(part) = parts.next() {
            if part == Component::CurDir {
                continue;
            }
            let Component::Normal(name) = part else {
                bail!("use a workspace-relative path without ..")
            };
            ensure!(
                !name.to_string_lossy().contains(':'),
                "invalid path component"
            );
            path.push(name);
            match path.symlink_metadata() {
                Ok(m) => {
                    ensure!(
                        !m.is_symlink() && path.canonicalize()?.starts_with(&self.root),
                        "link outside workspace policy"
                    );
                }
                Err(e)
                    if create
                        && parts.peek().is_none()
                        && e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(path)
    }

    pub(crate) fn run(&self, name: &str, args: &Value, cancel: &AtomicBool) -> Result<Value> {
        check(cancel)?;
        ensure!(self.names().iter().any(|n| n == name), "tool disabled");
        if self.dry_run {
            return Ok(json!({"dry_run":true}));
        }
        let dir = || {
            if args.get("path").is_some() {
                arg(args, "path")
            } else {
                Ok(".")
            }
        };
        match name {
            "ls" | "find" | "grep" => self.search(name, self.resolve(dir()?, false)?, args, cancel),
            "read" => {
                let text = read_text(&self.resolve(arg(args, "path")?, false)?)?;
                let offset = args
                    .get("offset")
                    .map(|n| n.as_u64().context("invalid offset"))
                    .transpose()?
                    .unwrap_or(0);
                ensure!(
                    offset <= text.len() as u64 && text.is_char_boundary(offset as usize),
                    "invalid UTF-8 byte offset"
                );
                let (chunk, truncated) = capped(&text[offset as usize..]);
                Ok(
                    json!({"text":chunk, "next_offset":offset + chunk.len() as u64, "truncated":truncated}),
                )
            }
            "write" | "edit" => {
                let path = self.resolve(arg(args, "path")?, name == "write")?;
                let content = if name == "edit" {
                    let text = read_text(&path)?;
                    let old = arg(args, "old")?;
                    ensure!(
                        !old.is_empty() && text.contains(old) && text.find(old) == text.rfind(old),
                        "old text must match exactly once"
                    );
                    text.replacen(old, arg(args, "new")?, 1)
                } else {
                    arg(args, "content")?.to_owned()
                };
                ensure!(!content.contains('\0'), "binary output");
                ensure!(content.len() as u64 <= MAX_FILE, "output too large");
                let mut temp =
                    tempfile::NamedTempFile::new_in(path.parent().context("no parent")?)?;
                if path.exists() {
                    ensure!(path.is_file(), "not a file");
                    temp.as_file()
                        .set_permissions(path.metadata()?.permissions())?;
                }
                temp.write_all(content.as_bytes())?;
                check(cancel)?;
                temp.persist(&path).map_err(|e| e.error)?;
                Ok(json!({"bytes":content.len(),"verified":read_text(&path)? == content}))
            }
            "bash" | "powershell" => self.command(name, arg(args, "command")?, cancel),
            _ => bail!("unknown tool"),
        }
    }

    fn search(
        &self,
        name: &str,
        start: PathBuf,
        args: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        let pattern = if name == "find" {
            Some(glob::Pattern::new(arg(args, "pattern")?)?)
        } else {
            None
        };
        let needle = if name == "grep" {
            Some(arg(args, "pattern")?)
        } else {
            None
        };
        let mut queue = vec![start];
        let mut remaining = OUTPUT;
        let mut budget = 4096;
        let mut bytes = 16 * 1024 * 1024;
        let mut hits = Vec::new();
        let mut cut = false;
        let mut skipped = 0;
        'dirs: while let Some(dir) = queue.pop() {
            for entry in fs::read_dir(dir)? {
                check(cancel)?;
                if budget == 0 {
                    cut = true;
                    break 'dirs;
                }
                budget -= 1;
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_symlink() || !(kind.is_dir() || kind.is_file()) {
                    skipped += 1;
                    continue;
                }
                let path = entry.path();
                let rel = path
                    .strip_prefix(&self.root)?
                    .to_string_lossy()
                    .into_owned();
                if self.resolve(&rel, false).is_err() {
                    skipped += 1;
                    continue;
                }
                if kind.is_dir() && name != "ls" {
                    queue.push(path.clone());
                }
                if let Some(query) = needle {
                    if !kind.is_file() {
                        continue;
                    }
                    let size = entry.metadata()?.len();
                    if size > MAX_FILE {
                        skipped += 1;
                        continue;
                    }
                    if size > bytes {
                        cut = true;
                        break 'dirs;
                    }
                    bytes -= size;
                    let Ok(text) = read_text(&path) else {
                        skipped += 1;
                        continue;
                    };
                    for (line, s) in text.lines().enumerate().filter(|(_, s)| s.contains(query)) {
                        let hit = format!(
                            "{}:{}: {}",
                            rel,
                            line + 1,
                            s.chars().take(400).collect::<String>()
                        );
                        if hit.len() + 1 > remaining {
                            cut = true;
                            break 'dirs;
                        }
                        remaining -= hit.len() + 1;
                        hits.push(hit);
                    }
                } else if pattern.as_ref().is_none_or(|p| {
                    p.matches_path(Path::new(&entry.file_name())) || p.matches(&rel)
                }) {
                    if rel.len() + 2 > remaining {
                        cut = true;
                        break 'dirs;
                    }
                    remaining -= rel.len() + 2;
                    hits.push(if kind.is_dir() {
                        format!("{rel}/")
                    } else {
                        rel
                    });
                }
            }
        }
        hits.sort();
        Ok(json!({"entries":hits,"truncated":cut,"skipped":skipped}))
    }

    fn command(&self, name: &str, command: &str, cancel: &AtomicBool) -> Result<Value> {
        let mut cmd = if name == "bash" {
            let mut cmd = Command::new("bash");
            cmd.args(["--noprofile", "--norc", "-c", command]);
            cmd
        } else {
            let mut cmd = Command::new(if cfg!(windows) {
                "powershell.exe"
            } else {
                "pwsh"
            });
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", command]);
            cmd
        };
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        check(cancel)?;
        let mut child = cmd
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let out = capture(child.stdout.take().unwrap());
        let err = capture(child.stderr.take().unwrap());
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if cancel.load(Ordering::Acquire) || started.elapsed() >= Duration::from_secs(20) {
                #[cfg(unix)]
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .status();
                #[cfg(windows)]
                let _ = Command::new("taskkill.exe")
                    .args(["/T", "/F", "/PID", &child.id().to_string()])
                    .status();
                let _ = child.kill();
                let _ = child.wait();
                bail!("command interrupted or timed out, inspect effects before retrying");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let (stdout, a) = out
            .recv_timeout(Duration::from_secs(1))
            .context("stdout still open")?;
        let (stderr, b) = err
            .recv_timeout(Duration::from_secs(1))
            .context("stderr still open")?;
        Ok(json!({"exit_code":status.code(),"stdout":stdout,"stderr":stderr,"truncated":a||b}))
    }
}

fn capture(mut reader: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<(String, bool)> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buf = [0; 4096];
        let mut truncated = false;
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            let keep = n.min(OUTPUT - bytes.len());
            bytes.extend_from_slice(&buf[..keep]);
            truncated |= keep < n;
        }
        let _ = tx.send((String::from_utf8_lossy(&bytes).into_owned(), truncated));
    });
    rx
}

#[derive(Default)]
pub(crate) struct Requests {
    next: u64,
    active: Option<(String, Arc<AtomicBool>)>,
    approval: Option<Approval>,
}

struct Approval {
    reply: tokio::sync::oneshot::Sender<bool>,
    until: tokio::time::Instant,
    events: Events,
}

impl Requests {
    pub fn cancel(&mut self) {
        if let Some((_, flag)) = self.active.take() {
            flag.store(true, Ordering::Release);
        }
        self.settle();
    }

    fn settle(&mut self) -> Option<Approval> {
        let ask = self.approval.take()?;
        ask.events.send(Event::ToolSettled { number: self.next });
        Some(ask)
    }

    pub fn answer(&mut self, number: u64, yes: bool) {
        if number == self.next {
            if let Some(ask) = self.settle() {
                // The timeout task may not have run yet.
                if tokio::time::Instant::now() < ask.until {
                    let _ = ask.reply.send(yes);
                }
            }
        }
    }

    pub fn finish(&mut self, id: &str) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|(pending, _)| pending == id)
        {
            self.active = None;
            self.settle();
            true
        } else {
            false
        }
    }

    /// Shares the same cancellation, pending-id and interruption fence as
    /// workspace requests, without requiring or granting directory access.
    pub fn inspect(
        &mut self,
        id: String,
        excluded: Vec<u32>,
        results: tokio::sync::mpsc::UnboundedSender<(String, Value)>,
    ) -> bool {
        if self.active.is_some() {
            return false;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.active = Some((id.clone(), cancelled.clone()));
        tokio::task::spawn_blocking(move || {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            #[cfg(all(feature = "native", target_os = "macos"))]
            let role = crate::hand::focus_role(&excluded).unwrap_or_default();
            #[cfg(not(all(feature = "native", target_os = "macos")))]
            let role = {
                let _ = excluded;
                kotodama_proto::collaboration::FocusRole::Unknown
            };
            if !cancelled.load(Ordering::Acquire) {
                let _ = results.send((id, json!({"role":role})));
            }
        });
        true
    }

    pub(crate) fn document(
        &mut self,
        id: String,
        excluded: Vec<u32>,
        hint: Arc<crate::executor::FrameHint>,
        requested: Option<String>,
        results: tokio::sync::mpsc::UnboundedSender<(String, Value)>,
    ) -> bool {
        if self.active.is_some() {
            return false;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.active = Some((id.clone(), cancelled.clone()));
        tokio::task::spawn_blocking(move || {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            #[cfg(all(feature = "native", target_os = "macos"))]
            let ready =
                crate::hand::document::bind(&hint, &excluded, &cancelled, requested.as_deref());
            #[cfg(not(all(feature = "native", target_os = "macos")))]
            let ready = {
                let _ = (hint, excluded, requested);
                false
            };
            if !cancelled.load(Ordering::Acquire) {
                let _ = results.send((id, json!({"ready":ready})));
            }
        });
        true
    }

    pub fn start(
        &mut self,
        workspace: &Workspace,
        id: String,
        name: String,
        args: Value,
        results: tokio::sync::mpsc::UnboundedSender<(String, Value)>,
    ) -> bool {
        if self.active.is_some()
            || !workspace.names().contains(&name)
            || !args.is_object()
            || args.to_string().len() > 65536
        {
            return false;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.active = Some((id.clone(), cancelled.clone()));
        let ask = if matches!(name.as_str(), "bash" | "powershell" | "edit" | "write") {
            self.next += 1;
            let (tx, rx) = tokio::sync::oneshot::channel();
            let until = tokio::time::Instant::now() + APPROVAL;
            let events = workspace.events.clone();
            if events.enabled() {
                events.send(Event::ToolConfirm {
                    number: self.next,
                    name: name.clone(),
                    args: args.clone(),
                    root: workspace.root.display().to_string(),
                    timeout_s: APPROVAL.as_secs(),
                });
            }
            self.approval = Some(Approval {
                reply: tx,
                until,
                events,
            });
            eprintln!("LOCAL approval required for {name} in {:?}: {args}\nShell commands have full user permissions. Type /allow-tool {} or /deny-tool {} within 30 s.",workspace.root,self.next,self.next);
            Some((rx, until))
        } else {
            None
        };
        let workspace = workspace.clone();
        tokio::spawn(async move {
            if let Some((rx, until)) = ask {
                if !matches!(tokio::time::timeout_at(until, rx).await, Ok(Ok(true))) {
                    let _ =
                        results.send((id, json!({"error":"local approval declined or expired"})));
                    return;
                }
            }
            let value =
                tokio::task::spawn_blocking(move || workspace.run(&name, &args, &cancelled)).await;
            let result = match value {
                Ok(Ok(data)) => data,
                Ok(Err(e))
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
                {
                    json!({"error":"entry not found","code":"not_found"})
                }
                Ok(Err(e)) => json!({"error":e.to_string()}),
                Err(_) => json!({"error":"workspace task failed"}),
            };
            let _ = results.send((id, result));
        });
        true
    }
}

impl Drop for Requests {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_tools_are_scoped_and_report_real_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("desk");
        fs::create_dir(&root).unwrap();
        let stop = AtomicBool::new(false);
        let readonly = Workspace::new(&root, false, false).unwrap();
        let ws = Workspace::new(&root, true, true).unwrap();
        assert_eq!(ws.names().len(), 8);
        assert!(readonly
            .run("write", &json!({"path":"a","content":"x"}), &stop)
            .is_err());
        assert!(readonly
            .run("bash", &json!({"command":"true"}), &stop)
            .is_err());
        for path in ["../outside", "/absolute", "sub/../escape", "file:stream"] {
            assert!(ws
                .run("write", &json!({"path":path,"content":"x"}), &stop)
                .is_err());
        }
        let run = |name, args: Value| ws.run(name, &args, &stop).unwrap();
        assert_eq!(
            run("write", json!({"path":"a.txt","content":"one two two"}))["verified"],
            true
        );
        assert!(ws
            .run(
                "edit",
                &json!({"path":"a.txt","old":"two","new":"x"}),
                &stop
            )
            .is_err());
        assert!(ws
            .run("write", &json!({"path":"a.txt","content":"a\0b"}), &stop)
            .is_err());
        run("edit", json!({"path":"a.txt","old":"one","new":"三个"}));
        assert_eq!(run("read", json!({"path":"a.txt"}))["text"], "三个 two two");
        assert_eq!(run("ls", json!({}))["entries"], json!(["a.txt"]));
        assert_eq!(
            run("find", json!({"pattern":"*.txt"}))["entries"],
            json!(["a.txt"])
        );
        assert_eq!(
            run("grep", json!({"pattern":"two"}))["entries"],
            json!(["a.txt:1: 三个 two two"])
        );
        assert!(ws
            .run("read", &json!({"path":"a.txt","offset":1}), &stop)
            .is_err());
        stop.store(true, Ordering::Release);
        assert!(ws
            .run("write", &json!({"path":"a.txt","content":"x"}), &stop)
            .is_err());
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).unwrap(),
            "三个 two two"
        );
    }

    #[cfg(windows)]
    #[test]
    fn powershell_returns_the_actual_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path(), false, true).unwrap();
        let result = ws
            .run(
                "powershell",
                &json!({"command":"Write-Output 'fixture'; exit 7"}),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(result["exit_code"], 7);
        assert_eq!(result["stdout"].as_str().unwrap().trim(), "fixture");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_and_captures_shell_status() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path(), true, true).unwrap();
        let stop = AtomicBool::new(false);
        std::os::unix::fs::symlink("..", tmp.path().join("escape")).unwrap();
        assert!(ws.run("ls", &json!({"path":"escape"}), &stop).is_err());
        let data = ws
            .run(
                "bash",
                &json!({"command":"printf abc; printf def >&2; exit 7"}),
                &stop,
            )
            .unwrap();
        assert_eq!(data["stdout"], "abc");
        assert_eq!(data["stderr"], "def");
        assert_eq!(data["exit_code"], 7);
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_approval_cannot_write() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path(), true, false).unwrap();
        let mut req = Requests::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for (number, id) in [(1, "a"), (2, "b")] {
            let args = json!({"path":"test","content":"late"});
            assert!(req.start(&ws, id.into(), "write".into(), args, tx.clone()));
            tokio::time::advance(APPROVAL).await;
            if number == 2 {
                req.answer(number, true);
            }
            let (id, data) = rx.recv().await.unwrap();
            assert!(data["error"].is_string());
            assert!(req.finish(&id));
            assert!(req.approval.is_none());
        }
        assert!(!tmp.path().join("test").exists());
    }

    #[tokio::test]
    async fn writes_require_the_matching_local_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path(), true, true).unwrap();
        let mut req = Requests::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let args = json!({"path":"test","content":"approved"});
        assert!(req.start(&ws, "a".into(), "write".into(), args.clone(), tx.clone()));
        req.cancel();
        req.answer(1, true);
        assert!(rx.recv().await.unwrap().1["error"].is_string());
        assert!(!tmp.path().join("test").exists());
        assert!(req.start(&ws, "b".into(), "write".into(), args, tx));
        req.answer(1, true);
        assert!(rx.try_recv().is_err());
        req.answer(2, true);
        let (id, data) = rx.recv().await.unwrap();
        assert!(req.finish(&id));
        assert_eq!(data["verified"], true);
    }
}
