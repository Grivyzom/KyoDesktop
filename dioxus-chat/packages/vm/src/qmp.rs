//! Cliente QMP (QEMU Machine Protocol) mínimo.
//!
//! Protocolo JSON delimitado por líneas. Cada orden lleva un `id` numérico para emparejar la
//! respuesta; los eventos asíncronos (`{"event": ...}`) se difunden por un canal broadcast.

use std::collections::HashMap;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::error::{Result, VmError};

#[derive(Clone, Debug, PartialEq)]
pub struct QmpEvent {
    pub event: String,
    pub data: Value,
}

struct Request {
    execute: String,
    arguments: Option<Value>,
    reply: oneshot::Sender<Result<Value>>,
}

#[derive(Clone)]
pub struct QmpClient {
    requests: mpsc::Sender<Request>,
    events: broadcast::Sender<QmpEvent>,
}

impl QmpClient {
    /// Lee el saludo de QEMU, negocia capacidades y lanza la tarea de E/S.
    pub async fn handshake<S>(stream: S) -> Result<Self>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (reader, mut writer) = tokio::io::split(stream);
        let mut lines = BufReader::new(reader).lines();

        let greeting = next_json(&mut lines).await?;
        if greeting.get("QMP").is_none() {
            return Err(VmError::Qmp(format!("saludo inesperado: {greeting}")));
        }

        write_json(&mut writer, &json!({ "execute": "qmp_capabilities" })).await?;
        loop {
            let msg = next_json(&mut lines).await?;
            if msg.get("return").is_some() {
                break;
            }
            if let Some(err) = msg.get("error") {
                return Err(VmError::Qmp(format!("qmp_capabilities: {err}")));
            }
        }

        let (req_tx, mut req_rx) = mpsc::channel::<Request>(32);
        let (ev_tx, _) = broadcast::channel(128);
        let events = ev_tx.clone();

        tokio::spawn(async move {
            let mut pending: HashMap<u64, oneshot::Sender<Result<Value>>> = HashMap::new();
            let mut next_id: u64 = 1;
            loop {
                tokio::select! {
                    req = req_rx.recv() => {
                        let Some(req) = req else { break };
                        let id = next_id;
                        next_id += 1;
                        let mut msg = json!({ "execute": req.execute, "id": id });
                        if let Some(args) = req.arguments {
                            msg["arguments"] = args;
                        }
                        if let Err(e) = write_json(&mut writer, &msg).await {
                            let _ = req.reply.send(Err(e));
                            break;
                        }
                        pending.insert(id, req.reply);
                    }
                    line = lines.next_line() => {
                        let Ok(Some(line)) = line else { break };
                        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                        if let Some(name) = msg.get("event").and_then(Value::as_str) {
                            let _ = ev_tx.send(QmpEvent {
                                event: name.to_string(),
                                data: msg.get("data").cloned().unwrap_or(Value::Null),
                            });
                            continue;
                        }
                        let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
                        if let Some(reply) = pending.remove(&id) {
                            let result = match (msg.get("return"), msg.get("error")) {
                                (Some(ret), _) => Ok(ret.clone()),
                                (_, Some(err)) => Err(VmError::Qmp(
                                    err.get("desc").and_then(Value::as_str).unwrap_or("error").to_string(),
                                )),
                                _ => Err(VmError::Qmp(format!("respuesta inválida: {msg}"))),
                            };
                            let _ = reply.send(result);
                        }
                    }
                }
            }
            for (_, reply) in pending.drain() {
                let _ = reply.send(Err(VmError::Qmp("conexión QMP cerrada".into())));
            }
        });

        Ok(Self { requests: req_tx, events })
    }

    pub async fn execute(&self, command: &str, arguments: Option<Value>) -> Result<Value> {
        let (reply, rx) = oneshot::channel();
        self.requests
            .send(Request { execute: command.to_string(), arguments, reply })
            .await
            .map_err(|_| VmError::Qmp("conexión QMP cerrada".into()))?;
        rx.await.map_err(|_| VmError::Qmp("conexión QMP cerrada".into()))?
    }

    pub fn events(&self) -> broadcast::Receiver<QmpEvent> {
        self.events.subscribe()
    }

    /// Reanuda la CPU (la VM arranca en pausa con `-S`).
    pub async fn cont(&self) -> Result<()> {
        self.execute("cont", None).await.map(drop)
    }

    /// Pulsa el botón de apagado ACPI: el invitado se apaga de forma ordenada.
    pub async fn system_powerdown(&self) -> Result<()> {
        self.execute("system_powerdown", None).await.map(drop)
    }

    pub async fn system_reset(&self) -> Result<()> {
        self.execute("system_reset", None).await.map(drop)
    }

    /// Cierra QEMU inmediatamente (equivale a desenchufar).
    pub async fn quit(&self) -> Result<()> {
        self.execute("quit", None).await.map(drop)
    }

    /// Conecta o desconecta el cable de red virtual sin reiniciar la VM.
    pub async fn set_link(&self, name: &str, up: bool) -> Result<()> {
        self.execute("set_link", Some(json!({ "name": name, "up": up })))
            .await
            .map(drop)
    }

    /// Estado de ejecución (`running`, `paused`, `shutdown`, ...).
    pub async fn query_status(&self) -> Result<String> {
        let ret = self.execute("query-status", None).await?;
        Ok(ret
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string())
    }
}

async fn next_json<R>(lines: &mut Lines<BufReader<R>>) -> Result<Value>
where
    R: AsyncRead + Unpin,
{
    loop {
        match lines.next_line().await? {
            Some(line) if line.trim().is_empty() => continue,
            Some(line) => return Ok(serde_json::from_str(&line)?),
            None => return Err(VmError::Qmp("conexión QMP cerrada".into())),
        }
    }
}

async fn write_json<W>(writer: &mut W, value: &Value) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Servidor QMP falso que responde a `qmp_capabilities`, `query-status` y `set_link`.
    async fn fake_qemu<S>(stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (r, mut w) = tokio::io::split(stream);
        let mut lines = BufReader::new(r).lines();
        w.write_all(b"{\"QMP\": {\"version\": {}, \"capabilities\": []}}\n").await.unwrap();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let id = msg.get("id").cloned();
            let reply = match msg["execute"].as_str().unwrap() {
                "qmp_capabilities" => json!({ "return": {} }),
                "query-status" => {
                    // Un evento intercalado no debe romper el emparejamiento.
                    w.write_all(b"{\"event\": \"RESUME\", \"data\": {}}\n").await.unwrap();
                    json!({ "return": { "status": "running", "running": true }, "id": id })
                }
                "set_link" => json!({ "return": {}, "id": id }),
                _ => json!({ "error": { "class": "CommandNotFound", "desc": "nope" }, "id": id }),
            };
            let mut out = serde_json::to_vec(&reply).unwrap();
            out.push(b'\n');
            w.write_all(&out).await.unwrap();
        }
    }

    #[tokio::test]
    async fn handshake_commands_and_events() {
        let (a, b) = tokio::io::duplex(8192);
        tokio::spawn(fake_qemu(b));
        let qmp = QmpClient::handshake(a).await.unwrap();
        let mut events = qmp.events();

        assert_eq!(qmp.query_status().await.unwrap(), "running");
        assert_eq!(events.recv().await.unwrap().event, "RESUME");
        qmp.set_link("net0", false).await.unwrap();

        let err = qmp.execute("bogus", None).await.unwrap_err();
        assert!(matches!(err, VmError::Qmp(ref m) if m == "nope"));
    }
}
