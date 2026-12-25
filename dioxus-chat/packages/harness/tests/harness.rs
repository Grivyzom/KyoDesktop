use async_trait::async_trait;
use kyo_harness::claude::Claude;
use kyo_harness::*;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kyo_harness_it_{}_{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap()
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Modelo de mentira: devuelve respuestas preparadas.
struct Script(Mutex<Vec<(TurnStop, Vec<Block>)>>);
#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "script"
    }
    fn model(&self) -> &str {
        "script"
    }
    async fn turn(
        &self,
        _: TurnRequest<'_>,
        _: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<TurnReply, ProviderError> {
        let (stop, blocks) = self.0.lock().unwrap().remove(0);
        Ok(TurnReply { message: Message::assistant(blocks, None), stop, usage: Usage::default() })
    }
}

/// Responde siempre lo mismo y cuenta cuántas veces se le preguntó.
struct Always(Decision, AtomicU32);
#[async_trait]
impl Approver for Always {
    async fn approve(&self, _: ApprovalRequest) -> Decision {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.clone()
    }
}

fn call(id: &str, name: &str, input: Value) -> Block {
    Block::ToolUse { id: id.into(), name: name.into(), input }
}
fn done() -> (TurnStop, Vec<Block>) {
    (TurnStop::EndTurn, vec![Block::Text { text: "listo".into() }])
}

struct Rig {
    agent: Agent,
    approver: Arc<Always>,
}
fn rig(dir: &TempDir, mode: PermissionMode, decision: Decision, script: Vec<(TurnStop, Vec<Block>)>) -> Rig {
    let approver = Arc::new(Always(decision, AtomicU32::new(0)));
    let agent = Agent::new(
        Arc::new(Script(Mutex::new(script))),
        ToolRegistry::local(),
        approver.clone(),
        ToolContext::new(Workspace::open(&dir.0).unwrap()),
        Session::in_memory("s"),
        AgentOptions { mode, ..Default::default() },
    );
    Rig { agent, approver }
}
impl Rig {
    async fn run(&mut self) -> StopCause {
        self.agent.run("haz algo", Arc::new(|_| {}), CancellationToken::new()).await.unwrap()
    }
    fn asked(&self) -> u32 {
        self.approver.1.load(Ordering::Relaxed)
    }
    fn results(&self) -> Vec<(String, bool)> {
        self.agent
            .session()
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .filter_map(|b| match b {
                Block::ToolResult { content, is_error, .. } => Some((content.clone(), *is_error)),
                _ => None,
            })
            .collect()
    }
}

#[tokio::test]
async fn reads_then_edits_keeping_crlf() {
    let dir = TempDir::new();
    dir.write("a.txt", "uno\r\ndos\r\ntres\r\n");
    let edit = json!({ "path": "a.txt", "old_text": "uno\ndos", "new_text": "1\n2" });
    let mut r = rig(&dir, PermissionMode::AcceptEdits, Decision::Deny, vec![
        (TurnStop::ToolUse, vec![call("0", "edit_file", edit.clone())]),
        (TurnStop::ToolUse, vec![call("1", "read_file", json!({ "path": "a.txt" }))]),
        (TurnStop::ToolUse, vec![call("2", "edit_file", edit)]),
        done(),
    ]);
    assert_eq!(r.run().await, StopCause::Done);
    let res = r.results();
    assert!(res[0].1, "editar sin haber leído debe fallar");
    assert_eq!(res[1].0, "1\tuno\n2\tdos\n3\ttres\n");
    assert!(!res[2].1, "{}", res[2].0);
    assert_eq!(dir.read("a.txt"), "1\r\n2\r\ntres\r\n");
    assert_eq!(r.asked(), 0);
}

#[tokio::test]
async fn permissions_are_enforced() {
    let dir = TempDir::new();
    dir.write(".env", "CLAVE=secreta");
    let write = |id: &str| (TurnStop::ToolUse, vec![call(id, "write_file", json!({ "path": "n.txt", "content": "x" }))]);
    let env = (TurnStop::ToolUse, vec![call("e", "read_file", json!({ "path": ".env" }))]);

    let mut plan = rig(&dir, PermissionMode::Plan, Decision::Allow, vec![write("1"), env.clone(), done()]);
    plan.run().await;
    assert_eq!(plan.asked(), 0);
    assert!(plan.results().iter().all(|r| r.1));

    let mut deny = rig(&dir, PermissionMode::Ask, Decision::Deny, vec![write("1"), env, done()]);
    deny.run().await;
    assert_eq!(deny.asked(), 2);
    assert!(deny.results().iter().all(|r| r.1 && !r.0.contains("secreta")));
    assert!(!dir.0.join("n.txt").exists());

    let mut grant = rig(&dir, PermissionMode::Ask, Decision::AllowForSession, vec![write("1"), write("2"), done()]);
    grant.run().await;
    assert_eq!(grant.asked(), 1);
    assert!(grant.results().iter().all(|r| !r.1));
}

#[tokio::test]
async fn detects_external_changes() {
    let dir = TempDir::new();
    dir.write("a.txt", "v1");
    let mut r = rig(&dir, PermissionMode::AcceptEdits, Decision::Deny, vec![
        (TurnStop::ToolUse, vec![call("1", "read_file", json!({ "path": "a.txt" }))]),
        done(),
        (TurnStop::ToolUse, vec![call("2", "write_file", json!({ "path": "a.txt", "content": "v2" }))]),
        done(),
    ]);
    r.run().await;
    dir.write("a.txt", "cambio del usuario");
    r.run().await;
    assert!(r.results()[1].1);
    assert_eq!(dir.read("a.txt"), "cambio del usuario");
}

#[tokio::test]
async fn search_skips_secrets_and_ignored() {
    let dir = TempDir::new();
    dir.write("src/a.rs", "let clave = 1;");
    dir.write("certs/x.pem", "clave");
    dir.write("out/b.txt", "clave");
    dir.write(".gitignore", "out/");
    let mut r = rig(&dir, PermissionMode::Ask, Decision::Deny, vec![
        (TurnStop::ToolUse, vec![
            call("1", "search_text", json!({ "pattern": "clave" })),
            call("2", "list_files", json!({ "glob": "*.rs" })),
            call("3", "list_files", json!({ "path": ".." })),
        ]),
        done(),
    ]);
    r.run().await;
    let res = r.results();
    assert_eq!(res[0].0, "src/a.rs:1: let clave = 1;");
    assert_eq!(res[1].0, "src/a.rs");
    assert!(res[2].1);
}

#[tokio::test]
async fn truncated_calls_never_run() {
    let dir = TempDir::new();
    let mut r = rig(&dir, PermissionMode::AcceptEdits, Decision::Allow, vec![(
        TurnStop::MaxTokens,
        vec![call("1", "write_file", json!({ "path": "n.txt", "content": "a medias" }))],
    )]);
    assert_eq!(r.run().await, StopCause::MaxTokens);
    assert!(!dir.0.join("n.txt").exists());
    assert_eq!(r.agent.session().messages().len(), 1);
}

#[cfg(windows)]
#[tokio::test]
async fn commands_report_output_and_exit_code() {
    let dir = TempDir::new();
    let run = |id: &str, c: &str| call(id, "run_command", json!({ "command": c }));
    let mut r = rig(&dir, PermissionMode::Ask, Decision::Allow, vec![
        (TurnStop::ToolUse, vec![
            run("1", "Write-Output \"año 'x' \"\"y\"\"\""),
            run("2", "cmd /c exit 3"),
            run("3", "Get-Item no_existe_xyz"),
        ]),
        done(),
    ]);
    r.run().await;
    let res = r.results();
    assert_eq!(res[0], ("[código de salida: 0]\naño 'x' \"y\"".into(), false));
    assert!(res[1].0.starts_with("[código de salida: 3]") && res[1].1);
    assert!(res[2].0.contains("no_existe_xyz") && res[2].1, "{}", res[2].0);
}

/// Cancelar mata también a los nietos: el archivo que escribirían nunca aparece.
#[cfg(windows)]
#[tokio::test]
async fn cancel_kills_the_process_tree() {
    let dir = TempDir::new();
    let cmd = "Set-Content inicio.txt x; powershell -NoProfile -Command \"Start-Sleep 4; Set-Content tarde.txt x\"";
    let mut r = rig(&dir, PermissionMode::Ask, Decision::Allow, vec![
        (TurnStop::ToolUse, vec![call("1", "run_command", json!({ "command": cmd }))]),
    ]);
    let cancel = CancellationToken::new();
    let (c, marker) = (cancel.clone(), dir.0.join("inicio.txt"));
    tokio::spawn(async move {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
        c.cancel();
    });
    let start = Instant::now();
    let stop = r.agent.run("x", Arc::new(|_| {}), cancel).await.unwrap();
    assert_eq!(stop, StopCause::Cancelled);
    assert!(r.results()[0].1, "toda llamada necesita resultado");
    assert!(start.elapsed() < Duration::from_secs(15));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!dir.0.join("tarde.txt").exists());
}

#[tokio::test]
async fn claude_round_trip() {
    use anthropic::transport::mock::MockHttpClient;
    use anthropic::types::beta::messages::BetaMessage;
    let dir = TempDir::new();
    dir.write("a.txt", "hola");
    // Un relevo a mitad de respuesta: lo anterior a `fallback` no debe ejecutarse ni reenviarse.
    let mut first = json!(BetaMessage::mock("x"));
    first["stop_reason"] = json!("tool_use");
    first["content"] = json!([
        { "type": "thinking", "thinking": "", "signature": "viejo" },
        { "type": "tool_use", "id": "t0", "name": "read_file", "input": { "path": "otro" } },
        { "type": "fallback", "from": { "model": "a" }, "to": { "model": "b" }, "trigger": { "type": "refusal", "category": null } },
        { "type": "thinking", "thinking": "Miro el archivo", "signature": "firma" },
        { "type": "tool_use", "id": "t1", "name": "read_file", "input": { "path": "a.txt" } }
    ]);
    let api = MockHttpClient::new();
    let first: BetaMessage = serde_json::from_value(first).unwrap();
    api.push_message_stream(first).push_message_stream(BetaMessage::mock("Dice hola"));

    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut agent = Agent::new(
        Arc::new(Claude::with_client(api.client(), "claude-opus-5-6")),
        ToolRegistry::local(),
        Arc::new(Always(Decision::Deny, AtomicU32::new(0))),
        ToolContext::new(Workspace::open(&dir.0).unwrap()),
        Session::create(&dir.0.join("sesiones"), "w", "m", "sistema".into()),
        AgentOptions::default(),
    );
    let stop = agent
        .run("¿qué dice a.txt?", Arc::new(move |e| sink.lock().unwrap().push(e)), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(stop, StopCause::Done);

    let requests = api.requests();
    let (one, two) = (requests[0].json(), requests[1].json());
    assert_eq!(one["model"], "claude-opus-5-6");
    assert_eq!(one["tools"].as_array().unwrap().len(), 6);
    // Prefijo idéntico entre turnos: condición de la caché y del razonamiento firmado.
    assert_eq!((&one["system"], &one["tools"]), (&two["system"], &two["tools"]));
    assert_eq!(one["messages"][0], two["messages"][0]);
    let echoed: Vec<&str> =
        two["messages"][1]["content"].as_array().unwrap().iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(echoed, ["fallback", "thinking", "tool_use"]);
    assert_eq!(two["messages"][1]["content"][1]["signature"], "firma");
    let result = &two["messages"][2]["content"][0];
    assert_eq!((&result["tool_use_id"], &result["content"]), (&json!("t1"), &json!("1\thola\n")));

    let events = events.lock().unwrap();
    let text: String = events.iter().filter_map(|e| match e { AgentEvent::TextDelta(t) => Some(t.as_str()), _ => None }).collect();
    assert_eq!(text, "Dice hola");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Progress(_))));

    // Tras guardar y cargar, la sesión es la misma.
    let loaded = Session::load(agent.session().path().unwrap()).unwrap();
    assert_eq!(loaded.messages(), agent.session().messages());
}
