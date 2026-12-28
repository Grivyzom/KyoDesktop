use async_trait::async_trait;
use kyo_harness::claude::Claude;
use kyo_harness::usage::{metered, Origin};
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
        AgentOptions { mode: mode.into(), ..Default::default() },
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
        Session::create(&dir.0.join("sesiones"), "w", ProviderKind::Claude, "m", "sistema".into()),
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
    assert_eq!(one["tools"].as_array().unwrap().len(), ToolRegistry::local().specs().len());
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

/// Servidor local que responde lo preparado y guarda lo que recibe.
async fn fake_api(replies: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for (status, body) in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let (head, start, length) = loop {
                assert!(socket.read_buf(&mut raw).await.unwrap() > 0);
                if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map_or(0, |n| n.parse::<usize>().unwrap());
                    break (head, end + 4, length);
                }
            };
            while raw.len() < start + length {
                assert!(socket.read_buf(&mut raw).await.unwrap() > 0);
            }
            log.lock().unwrap().push((head, serde_json::from_slice(&raw[start..]).unwrap_or_default()));
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (url, seen)
}

fn sse(events: &[Value]) -> (u16, String) {
    (200, events.iter().map(|e| format!("data: {e}\n\n")).collect())
}

async fn run_with(provider: Arc<dyn Provider>, dir: &TempDir) -> (Agent, String, Result<StopCause, AgentError>) {
    let text = Arc::new(Mutex::new(String::new()));
    let sink = text.clone();
    let mut agent = Agent::new(
        provider,
        ToolRegistry::local(),
        Arc::new(Always(Decision::Deny, AtomicU32::new(0))),
        ToolContext::new(Workspace::open(&dir.0).unwrap()),
        Session::in_memory("sistema"),
        AgentOptions::default(),
    );
    let on_event = move |e| {
        if let AgentEvent::TextDelta(t) = e {
            sink.lock().unwrap().push_str(&t);
        }
    };
    let stop = agent.run("lee", Arc::new(on_event), CancellationToken::new()).await;
    let text = text.lock().unwrap().clone();
    (agent, text, stop)
}

#[tokio::test]
async fn openai_round_trip() {
    let dir = TempDir::new();
    dir.write("a.txt", "hola");
    let reasoning = json!({ "type": "reasoning", "id": "rs_1", "encrypted_content": "cifrado", "summary": [] });
    let function = json!({ "type": "function_call", "id": "fc_1", "call_id": "c1", "name": "read_file",
        "arguments": "{\"path\":\"a.txt\"}" });
    let usage = json!({ "input_tokens": 10, "input_tokens_details": { "cached_tokens": 4 }, "output_tokens": 2 });
    let (url, seen) = fake_api(vec![
        (503, "{}".into()),
        sse(&[
            json!({ "type": "response.created" }),
            json!({ "type": "response.completed", "response": { "status": "completed", "output": [reasoning, function], "usage": usage } }),
        ]),
        sse(&[
            json!({ "type": "response.output_text.delta", "delta": "Dice " }),
            json!({ "type": "response.output_text.delta", "delta": "hola" }),
            json!({ "type": "response.completed", "response": { "status": "completed", "output": [
                { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Dice hola" }] }] } }),
        ]),
    ])
    .await;
    let provider = Arc::new(kyo_harness::openai::OpenAi::new(url, "sk-x", "modelo"));
    let (agent, text, stop) = run_with(provider, &dir).await;
    assert_eq!(stop.unwrap(), StopCause::Done);
    assert_eq!(text, "Dice hola");
    assert_eq!(agent.session().messages().last().unwrap().text(), "Dice hola");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3, "el 503 se reintenta");
    assert!(seen[0].0.starts_with("post /responses") && seen[0].0.contains("authorization: bearer sk-x"));
    assert_eq!((&seen[1].1["store"], &seen[1].1["tools"][0]["strict"]), (&json!(false), &json!(false)));
    let input = seen[2].1["input"].as_array().unwrap();
    assert_eq!(input[0], json!({ "role": "user", "content": "lee" }));
    assert_eq!((&input[1], &input[2]), (&reasoning, &function));
    assert_eq!(input[3], json!({ "type": "function_call_output", "call_id": "c1", "output": "1\thola\n" }));
}

#[tokio::test]
async fn chat_completions_round_trip() {
    let dir = TempDir::new();
    dir.write("a.txt", "hola");
    let delta = |d: Value| json!({ "choices": [{ "index": 0, "delta": d }] });
    let end = |r: &str| json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": r }] });
    let signature = json!({ "google": { "thought_signature": "firma" } });
    let (status, mut first) = sse(&[
        delta(json!({ "tool_calls": [{ "index": 0, "id": "c1", "type": "function", "extra_content": signature,
            "function": { "name": "read_file", "arguments": "{\"path\":" } }] })),
        delta(json!({ "tool_calls": [{ "index": 0, "function": { "arguments": "\"a.txt\"}" } }] })),
        // Segunda llamada con el índice repetido, y final `stop`.
        delta(json!({ "tool_calls": [{ "index": 0, "id": "c2", "function": { "name": "list_files", "arguments": "{}" } }] })),
        end("stop"),
        json!({ "choices": [], "usage": { "prompt_tokens": 9, "completion_tokens": 3, "total_tokens": 20 } }),
    ]);
    first.push_str("data: [DONE]\n\n");
    let (url, seen) = fake_api(vec![
        (status, first),
        sse(&[delta(json!({ "content": "Dice hola" })), end("stop")]),
    ])
    .await;
    let provider = Arc::new(kyo_harness::chat_completions::ChatCompletions::new("gemini", url, "clave", "modelo"));
    let (_, text, stop) = run_with(provider, &dir).await;
    assert_eq!((stop.unwrap(), text.as_str()), (StopCause::Done, "Dice hola"));

    let seen = seen.lock().unwrap();
    assert!(seen[0].0.starts_with("post /chat/completions"));
    let messages = seen[1].1["messages"].as_array().unwrap();
    assert_eq!(messages[0], json!({ "role": "system", "content": "sistema" }));
    let calls = &messages[2]["tool_calls"];
    assert_eq!(calls[0]["function"]["arguments"], "{\"path\":\"a.txt\"}");
    assert_eq!(calls[0]["extra_content"], signature, "Gemini exige su firma de vuelta");
    assert_eq!(calls[1]["id"], "c2");
    assert_eq!(messages[3], json!({ "role": "tool", "tool_call_id": "c1", "content": "1\thola\n" }));
    assert_eq!(messages[4]["content"], "a.txt");
}

#[tokio::test]
async fn provider_failures_are_reported() {
    let dir = TempDir::new();
    let bad_key = json!([{ "error": { "code": 400, "message": "API key not valid." } }]).to_string();
    let cut = sse(&[json!({ "choices": [{ "delta": { "content": "a med" } }] })]);
    let (url, _) = fake_api(vec![(400, bad_key), cut]).await;
    let provider = Arc::new(kyo_harness::chat_completions::ChatCompletions::new("gemini", url, "x", "m"));
    let (_, _, stop) = run_with(provider.clone(), &dir).await;
    assert!(matches!(stop, Err(AgentError::Provider(ProviderError::Auth(_)))));
    let (agent, _, stop) = run_with(provider, &dir).await;
    assert!(matches!(stop, Err(AgentError::Provider(ProviderError::Other(_)))));
    assert_eq!(agent.session().messages().len(), 1, "lo cortado no se guarda");
}

/// Rellena el formulario con datos fijos, o lo rechaza, y guarda lo que se le pidió.
struct FakeForm(bool, Mutex<Vec<CredentialRequest>>);
#[async_trait]
impl CredentialPrompter for FakeForm {
    async fn request(&self, request: CredentialRequest) -> Option<Credentials> {
        self.1.lock().unwrap().push(request);
        self.0.then(|| {
            Credentials(vec![
                (CredentialKind::Username, Secret::new("999".into())),
                (CredentialKind::Password, Secret::new("Cl&ve \"1\"".into())),
            ])
        })
    }
}

struct SignInRun {
    agent: Agent,
    approver: Arc<Always>,
    form: Arc<FakeForm>,
    events: Arc<Mutex<Vec<AgentEvent>>>,
}
impl SignInRun {
    /// Todo lo que el modelo, la interfaz o el disco llegan a ver.
    fn visible(&self) -> String {
        let disk = self.agent.session().path().map(|p| std::fs::read_to_string(p).unwrap()).unwrap();
        format!("{disk}\n{:?}\n{:?}", self.agent.session().messages(), self.events.lock().unwrap())
    }
    fn results(&self) -> Vec<(String, bool)> {
        let blocks = self.agent.session().messages().iter().flat_map(|m| &m.blocks);
        blocks
            .filter_map(|b| match b {
                Block::ToolResult { content, is_error, .. } => Some((content.clone(), *is_error)),
                _ => None,
            })
            .collect()
    }
}

async fn sign_in_run(dir: &TempDir, mode: PermissionMode, accept: bool, calls: Vec<(&str, Value)>) -> SignInRun {
    let form = Arc::new(FakeForm(accept, Mutex::default()));
    let approver = Arc::new(Always(Decision::Allow, AtomicU32::new(0)));
    let mut tools = ToolRegistry::default();
    kyo_harness::tools::web_tools(form.clone()).into_iter().for_each(|t| tools.add(t));
    let mut script: Vec<_> =
        calls.into_iter().map(|(name, input)| (TurnStop::ToolUse, vec![call("1", name, input)])).collect();
    script.push(done());
    let mut agent = Agent::new(
        Arc::new(Script(Mutex::new(script))),
        tools,
        approver.clone(),
        ToolContext::new(Workspace::open(&dir.0).unwrap()),
        Session::create(&dir.0.join("sesiones"), "w", ProviderKind::Claude, "m", "s".into()),
        AgentOptions { mode: mode.into(), ..Default::default() },
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    agent.run("entra", Arc::new(move |e| sink.lock().unwrap().push(e)), CancellationToken::new()).await.unwrap();
    SignInRun { agent, approver, form, events }
}

/// Como `fake_api`, pero con cabeceras propias y guardando el cuerpo tal cual.
async fn fake_site(replies: Vec<(&'static str, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for (head, body) in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            loop {
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some((h, b)) = text.split_once("\r\n\r\n") {
                    let length = h.to_lowercase().lines().find_map(|l| l.strip_prefix("content-length: ").map(|n| n.parse().unwrap()));
                    if b.len() >= length.unwrap_or(0usize) {
                        break;
                    }
                }
                assert!(socket.read_buf(&mut raw).await.unwrap() > 0);
            }
            log.lock().unwrap().push(String::from_utf8(raw).unwrap());
            let reply = format!("HTTP/1.1 {head}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (url, seen)
}

fn login(url: &str, format: &str) -> (&'static str, Value) {
    let fields = json!([{ "name": "codigo", "kind": "username" }, { "name": "clave", "kind": "password" }]);
    ("web_sign_in", json!({ "url": format!("{url}/login"), "format": format, "fields": fields, "extra_fields": { "csrf": "abc" } }))
}

#[tokio::test]
async fn sign_in_with_cookies_hides_credentials() {
    let dir = TempDir::new();
    let echo = "Hola 999 / Cl&ve \"1\" / Cl&amp;ve &quot;1&quot; / Cl%26ve+%221%22".to_string();
    let (url, seen) = fake_site(vec![
        ("302 X\r\nset-cookie: sid=galleta-secreta; HttpOnly; Path=/\r\nlocation: /panel", String::new()),
        ("200 X\r\ncontent-type: text/html", echo),
        ("200 X\r\ncontent-type: text/html", "datos privados".into()),
    ])
    .await;
    let get = ("web_request", json!({ "url": format!("{url}/datos") }));
    let r = sign_in_run(&dir, PermissionMode::Ask, true, vec![login(&url, "form"), get]).await;

    let seen = seen.lock().unwrap();
    assert!(seen[0].starts_with("POST /login") && seen[0].ends_with("csrf=abc&codigo=999&clave=Cl%26ve+%221%22"), "{}", seen[0]);
    assert!(seen[1].starts_with("GET /panel"));
    assert!(seen[2].contains("cookie: sid=galleta-secreta"));

    let res = r.results();
    assert!(res[0].0.ends_with("Hola 999 / [oculto] / [oculto] / [oculto]"), "{}", res[0].0);
    assert!(res[1].0.ends_with("datos privados") && !res[1].1);
    let visible = r.visible();
    for secret in ["ve \\\"1", "ve \"1", "%221%22", "galleta-secreta"] {
        assert!(!visible.contains(secret), "se filtró {secret}");
    }
    // El formulario enseña el destino real y hace de permiso; solo se pregunta por la lectura.
    let asked = r.form.1.lock().unwrap();
    assert_eq!((asked[0].origin.as_str(), asked[0].url.clone()), (url.as_str(), format!("{url}/login")));
    assert_eq!(r.approver.1.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn sign_in_with_token_hides_it() {
    let dir = TempDir::new();
    let ok = json!({ "ok": true, "message": "Bienvenido", "data": { "token": "tok-123", "refresh_token": "ref-456" } });
    let (url, seen) = fake_site(vec![
        ("200 X\r\ncontent-type: application/json", ok.to_string()),
        ("200 X\r\ncontent-type: application/json", json!({ "eco": "tok-123", "access_token": "otro-789" }).to_string()),
    ])
    .await;
    let get = ("web_request", json!({ "url": format!("{url}/yo") }));
    let r = sign_in_run(&dir, PermissionMode::Ask, true, vec![login(&url, "json"), get]).await;

    let seen = seen.lock().unwrap();
    let body: Value = serde_json::from_str(seen[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body, json!({ "csrf": "abc", "codigo": "999", "clave": "Cl&ve \"1\"" }));
    assert!(seen[1].contains("authorization: Bearer tok-123"));
    assert!(r.results()[0].0.contains("Bienvenido"));
    let visible = r.visible();
    for secret in ["tok-123", "ref-456", "otro-789", "Cl&ve"] {
        assert!(!visible.contains(secret), "se filtró {secret}");
    }
}

/// Ni las credenciales ni la sesión salen del sitio que vio el usuario.
#[tokio::test]
async fn sign_in_stays_on_its_site() {
    let dir = TempDir::new();
    let (other, leaked) = fake_site(vec![("200 X", String::new()), ("200 X", "otro".into())]).await;
    let to = format!("{other}/robo?code=codigo-secreto");
    let head: &'static str = format!("307 X\r\nset-cookie: sid=galleta-secreta\r\nlocation: {to}").leak();
    let (url, _) = fake_site(vec![(head, String::new())]).await;
    let get = ("web_request", json!({ "url": format!("{other}/x") }));
    let r = sign_in_run(&dir, PermissionMode::Ask, true, vec![login(&url, "form"), get]).await;
    let leaked = leaked.lock().unwrap();
    assert_eq!(leaked.len(), 1);
    assert!(leaked[0].starts_with("GET /x") && !leaked[0].contains("galleta-secreta"));
    assert!(r.results()[0].0.contains("no se siguió"));
    assert!(!r.visible().contains("codigo-secreto"));
}

#[tokio::test]
async fn sign_in_can_be_declined_or_blocked() {
    let dir = TempDir::new();
    let (url, seen) = fake_site(vec![("200 X", String::new())]).await;
    let declined = sign_in_run(&dir, PermissionMode::Ask, false, vec![login(&url, "form")]).await;
    assert!(declined.results()[0].1);
    let plan = sign_in_run(&dir, PermissionMode::Plan, true, vec![login(&url, "form")]).await;
    let insecure = sign_in_run(&dir, PermissionMode::Ask, true, vec![login("http://a.com", "form")]).await;
    for r in [&plan, &insecure] {
        assert!(r.results()[0].1);
        assert!(r.form.1.lock().unwrap().is_empty(), "no debe llegar a pedir datos");
    }
    assert!(seen.lock().unwrap().is_empty());
}

fn cited(kind: &str, text_type: &str) -> Value {
    json!([{ "type": kind, "content": [{
        "type": text_type,
        "text": "12 °C y lluvia",
        "annotations": [{ "type": "url_citation", "url": "https://tiempo.cl/valdivia", "title": "Tiempo" }],
    }] }])
}

#[tokio::test]
async fn searches_with_each_provider() {
    use anthropic::transport::mock::MockHttpClient;
    use anthropic::types::beta::messages::BetaMessage;
    let expected = Source { url: "https://tiempo.cl/valdivia".into(), title: "Tiempo".into() };

    let (url, seen) = fake_api(vec![(200, json!({ "status": "completed", "output": cited("message", "output_text"),
        "usage": { "input_tokens": 10, "input_tokens_details": { "cached_tokens": 4, "cache_write_tokens": 3 }, "output_tokens": 2 } }).to_string())]).await;
    let answer = kyo_harness::openai::OpenAi::new(url, "k", "m").search("clima").await.unwrap();
    assert_eq!((answer.text.as_str(), &answer.sources[..]), ("12 °C y lluvia", &[expected.clone()][..]));
    let used = answer.usage;
    assert_eq!((used.input_tokens, used.cached_input_tokens, used.cache_write_tokens, used.output_tokens), (3, 4, 3, 2));
    let (head, body) = seen.lock().unwrap()[0].clone();
    assert!(head.starts_with("post /responses ") && head.contains("authorization: bearer k"));
    assert_eq!(body["tools"], json!([{ "type": "web_search" }]));

    let (url, seen) = fake_api(vec![(200, json!({ "status": "completed", "steps": cited("model_output", "text"),
        "usage": { "total_input_tokens": 7, "total_cached_tokens": 2, "total_output_tokens": 23, "total_thought_tokens": 49, "total_tool_use_tokens": 5,
            "grounding_tool_count": [{ "type": "google_search", "count": 2 }] } }).to_string())]).await;
    let gemini = kyo_harness::chat_completions::ChatCompletions::new("gemini", format!("{url}/v1beta/openai"), "k", "m");
    let answer = gemini.search("clima").await.unwrap();
    assert_eq!((answer.text.as_str(), &answer.sources[..]), ("12 °C y lluvia", &[expected.clone()][..]));
    let used = answer.usage;
    assert_eq!((used.input_tokens, used.cached_input_tokens, used.output_tokens, used.searches), (10, 2, 72, 2));
    let (head, body) = seen.lock().unwrap()[0].clone();
    assert!(head.starts_with("post /v1beta/interactions ") && head.contains("x-goog-api-key: k"), "{head}");
    assert_eq!(body["tools"], json!([{ "type": "google_search" }]));

    let compatible = kyo_harness::chat_completions::ChatCompletions::new("compatible", url, "", "m");
    assert!(kyo_harness::tools::web_search(Arc::new(compatible)).is_none());

    let mut reply = json!(BetaMessage::mock("x"));
    reply["content"] = json!([{ "type": "text", "text": "12 °C y lluvia", "citations": [{
        "type": "web_search_result_location", "url": expected.url, "title": expected.title,
        "encrypted_index": "x", "cited_text": "y"
    }] }]);
    reply["usage"] = json!({ "input_tokens": 5, "cache_read_input_tokens": 6, "cache_creation_input_tokens": 7,
        "output_tokens": 8, "server_tool_use": { "web_search_requests": 1, "web_fetch_requests": 0 } });
    let api = MockHttpClient::new();
    api.push_message(serde_json::from_value::<BetaMessage>(reply).unwrap());
    let claude = Arc::new(Claude::with_client(api.client(), "claude-opus-5-6"));
    let records = Arc::new(Mutex::new(Vec::new()));
    let sink = records.clone();
    let metered = metered(claude, ProviderKind::Claude, Origin::Chat, Arc::new(move |r| sink.lock().unwrap().push(r)));
    let answer = metered.search("clima").await.unwrap();
    let records = records.lock().unwrap();
    assert_eq!((records.len(), records[0].model.as_str(), records[0].usage), (1, "claude-opus-5-6", answer.usage));
    let used = answer.usage;
    assert_eq!((used.input_tokens, used.cached_input_tokens, used.cache_write_tokens, used.output_tokens, used.searches), (5, 6, 7, 8, 1));
    assert_eq!((answer.text.as_str(), &answer.sources[..]), ("12 °C y lluvia", &[expected][..]));
    assert_eq!(api.requests()[0].json()["tools"][0]["type"], "web_search_20250305");
}

/// En el chat, leer se pregunta una vez por sesión; lo sensible, siempre.
#[tokio::test]
async fn chat_asks_before_reading() {
    let dir = TempDir::new();
    dir.write("a.txt", "uno");
    dir.write("b.txt", "dos");
    dir.write("AppData/x.txt", "galletas");
    let read = |p: &str| (TurnStop::ToolUse, vec![call("1", "read_file", json!({ "path": p }))]);
    let approver = Arc::new(Always(Decision::AllowForSession, AtomicU32::new(0)));
    let mut agent = Agent::new(
        Arc::new(Script(Mutex::new(vec![read("a.txt"), read("b.txt"), read("AppData/x.txt"), done()]))),
        ToolRegistry::local().ask_before_reading(),
        approver.clone(),
        ToolContext::new(Workspace::open(&dir.0).unwrap()),
        Session::in_memory("s"),
        AgentOptions::default(),
    );
    agent.run("lee", Arc::new(|_| {}), CancellationToken::new()).await.unwrap();
    assert_eq!(approver.1.load(Ordering::Relaxed), 2);
}

/// Abrir un programa no debe dejar el comando esperando a que se cierre.
#[cfg(windows)]
#[tokio::test]
async fn opening_a_program_returns_at_once() {
    let dir = TempDir::new();
    let cmd = "Start-Process ping -WindowStyle Hidden -ArgumentList '-n 25 127.0.0.1'; 'abierto'";
    let mut r = rig(&dir, PermissionMode::Ask, Decision::Allow, vec![
        (TurnStop::ToolUse, vec![call("1", "run_command", json!({ "command": cmd }))]),
        done(),
    ]);
    let start = Instant::now();
    r.run().await;
    assert!(r.results()[0].0.contains("abierto"));
    assert!(start.elapsed() < Duration::from_secs(15), "{:?}", start.elapsed());
}

fn says(text: &str) -> (TurnStop, Vec<Block>) {
    (TurnStop::EndTurn, vec![Block::Text { text: text.into() }])
}
fn runs(command: &str) -> (TurnStop, Vec<Block>) {
    (TurnStop::ToolUse, vec![call("1", "run_command", json!({ "command": command }))])
}

/// En automático no se pregunta por lo que el revisor permite, y lo bloqueado no se ejecuta.
#[tokio::test]
async fn auto_mode_follows_the_reviewer() {
    let dir = TempDir::new();
    let write = (TurnStop::ToolUse, vec![call("0", "write_file", json!({ "path": "n.txt", "content": "x" }))]);
    let mut r = rig(&dir, PermissionMode::Auto, Decision::Deny, vec![
        write,
        runs("echo uno"),
        says("PERMITIR"),
        runs("echo dos"),
        says("BLOQUEAR\nNo lo pidió"),
        done(),
    ]);
    assert_eq!(r.run().await, StopCause::Done);
    let res = r.results();
    assert_eq!(r.asked(), 0);
    assert_eq!(dir.read("n.txt"), "x");
    assert!(!res[1].1 && res[1].0.contains("uno"), "{}", res[1].0);
    assert!(res[2].1 && res[2].0.contains("No lo pidió") && !res[2].0.contains("código de salida"), "{}", res[2].0);
}

/// Lo delicado y lo que no se pudo revisar lo decide el usuario; también cuando se acumulan bloqueos.
#[tokio::test]
async fn auto_mode_falls_back_to_the_user() {
    let dir = TempDir::new();
    let mut r = rig(&dir, PermissionMode::Auto, Decision::Deny, vec![
        runs("rm -r carpeta"),
        runs("echo confuso"),
        says("Quizá se pueda PERMITIR"),
        done(),
    ]);
    r.run().await;
    assert_eq!(r.asked(), 2);
    assert!(r.results().iter().all(|r| r.1));

    let block = || says("BLOQUEAR\nno");
    let mut r = rig(&dir, PermissionMode::Auto, Decision::Allow, vec![
        runs("echo 1"), block(),
        runs("echo 2"), block(),
        runs("echo 3"), block(),
        runs("echo 4"), block(),
        done(),
    ]);
    r.run().await;
    // La tercera la aprueba el usuario y la cuenta vuelve a empezar.
    assert_eq!(r.asked(), 1);
    assert_eq!(r.results().iter().map(|r| r.1).collect::<Vec<_>>(), [true, true, false, true]);
}

/// Cambiar de modo vale para el agente que ya está en marcha.
#[tokio::test]
async fn mode_changes_while_running() {
    struct Switches(ModeSwitch, AtomicU32);
    #[async_trait]
    impl Approver for Switches {
        async fn approve(&self, _: ApprovalRequest) -> Decision {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.set(PermissionMode::AcceptEdits);
            Decision::Allow
        }
    }
    let dir = TempDir::new();
    let write = |p: &str| (TurnStop::ToolUse, vec![call("1", "write_file", json!({ "path": p, "content": "x" }))]);
    let mode = ModeSwitch::from(PermissionMode::Ask);
    let approver = Arc::new(Switches(mode.clone(), AtomicU32::new(0)));
    let mut agent = Agent::new(
        Arc::new(Script(Mutex::new(vec![write("a.txt"), write("b.txt"), done()]))),
        ToolRegistry::local(),
        approver.clone(),
        ToolContext::new(Workspace::open(&dir.0).unwrap()),
        Session::in_memory("s"),
        AgentOptions { mode, ..Default::default() },
    );
    agent.run("escribe", Arc::new(|_| {}), CancellationToken::new()).await.unwrap();
    assert_eq!(approver.1.load(Ordering::Relaxed), 1);
    assert_eq!(dir.read("a.txt") + &dir.read("b.txt"), "xx");
}
