//! Reparto de la consola de la VM entre varios clientes.
//!
//! La salida del puerto serie se guarda en un historial acotado (scrollback) y se difunde a
//! todos los suscriptores; la entrada de cualquier cliente se escribe en la VM. Así la vista de
//! escritorio y, en el futuro, una consola web pueden compartir la misma sesión.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};

/// Tamaño por defecto del historial: 512 KiB.
pub const DEFAULT_SCROLLBACK: usize = 512 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum ConsoleEvent {
    /// Bytes emitidos por la VM (texto UTF-8 con secuencias ANSI, posiblemente partido).
    Output(Arc<[u8]>),
    /// La conexión con la consola terminó (VM apagada o QEMU cerrado).
    Closed,
}

struct Inner {
    tx: broadcast::Sender<ConsoleEvent>,
    input: mpsc::Sender<Vec<u8>>,
    scrollback: Mutex<VecDeque<u8>>,
    capacity: usize,
    closed: AtomicBool,
}

#[derive(Clone)]
pub struct ConsoleHub {
    inner: Arc<Inner>,
}

impl ConsoleHub {
    /// Toma posesión del flujo de la consola y lanza las tareas de lectura y escritura.
    pub fn spawn<S>(stream: S, capacity: usize) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (tx, _) = broadcast::channel(1024);
        let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(256);
        let inner = Arc::new(Inner {
            tx,
            input: input_tx,
            scrollback: Mutex::new(VecDeque::with_capacity(capacity.min(64 * 1024))),
            capacity,
            closed: AtomicBool::new(false),
        });

        let (mut reader, mut writer) = tokio::io::split(stream);

        let reader_inner = inner.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => reader_inner.publish(&buf[..n]),
                }
            }
            reader_inner.closed.store(true, Ordering::SeqCst);
            let _ = reader_inner.tx.send(ConsoleEvent::Closed);
        });

        tokio::spawn(async move {
            while let Some(data) = input_rx.recv().await {
                if writer.write_all(&data).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        });

        Self { inner }
    }

    /// Devuelve el historial actual y un receptor de eventos posteriores, sin huecos ni duplicados.
    pub fn subscribe(&self) -> (Vec<u8>, broadcast::Receiver<ConsoleEvent>) {
        let guard = self.inner.scrollback.lock().unwrap();
        let snapshot: Vec<u8> = guard.iter().copied().collect();
        let rx = self.inner.tx.subscribe();
        drop(guard);
        (snapshot, rx)
    }

    /// Envía bytes (teclas, texto pegado) a la VM.
    pub async fn write(&self, data: impl Into<Vec<u8>>) -> bool {
        self.inner.input.send(data.into()).await.is_ok()
    }

    /// Emisor clonable para clientes que escriben desde otras tareas.
    pub fn input(&self) -> mpsc::Sender<Vec<u8>> {
        self.inner.input.clone()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }
}

impl Inner {
    fn publish(&self, chunk: &[u8]) {
        // El bloqueo cubre historial + envío para que `subscribe` sea atómico.
        let mut guard = self.scrollback.lock().unwrap();
        guard.extend(chunk.iter().copied());
        if guard.len() > self.capacity {
            let excess = guard.len() - self.capacity;
            guard.drain(..excess);
        }
        let _ = self.tx.send(ConsoleEvent::Output(Arc::from(chunk)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn broadcasts_output_and_forwards_input() {
        let (vm_side, kyo_side) = tokio::io::duplex(4096);
        let hub = ConsoleHub::spawn(kyo_side, 16);
        let (mut vm_r, mut vm_w) = tokio::io::split(vm_side);

        let (_, mut rx_a) = hub.subscribe();
        let (_, mut rx_b) = hub.subscribe();

        vm_w.write_all(b"login: ").await.unwrap();
        for rx in [&mut rx_a, &mut rx_b] {
            match rx.recv().await.unwrap() {
                ConsoleEvent::Output(b) => assert_eq!(&*b, b"login: "),
                other => panic!("evento inesperado {other:?}"),
            }
        }

        assert!(hub.write(b"kyo\n".to_vec()).await);
        let mut got = [0u8; 4];
        vm_r.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"kyo\n");
    }

    #[tokio::test]
    async fn scrollback_is_bounded_and_replayed() {
        let (vm_side, kyo_side) = tokio::io::duplex(4096);
        let hub = ConsoleHub::spawn(kyo_side, 8);
        let (_vm_r, mut vm_w) = tokio::io::split(vm_side);
        let (_, mut rx) = hub.subscribe();

        vm_w.write_all(b"0123456789AB").await.unwrap();
        let mut total = 0;
        while total < 12 {
            if let ConsoleEvent::Output(b) = rx.recv().await.unwrap() {
                total += b.len();
            }
        }
        let (snapshot, _) = hub.subscribe();
        assert_eq!(snapshot, b"456789AB");
    }

    #[tokio::test]
    async fn reports_closed() {
        let (vm_side, kyo_side) = tokio::io::duplex(64);
        let hub = ConsoleHub::spawn(kyo_side, 64);
        let (_, mut rx) = hub.subscribe();
        drop(vm_side);
        assert_eq!(rx.recv().await.unwrap(), ConsoleEvent::Closed);
        assert!(hub.is_closed());
    }
}
