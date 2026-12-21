use anyhow::{Context, Result, bail, ensure};
use bytes::BufMut;
use std::{
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot, watch},
    time::timeout,
};

pub struct ControlProtocol;
impl ControlProtocol {
    pub fn key_event(action: u8, code: u32, repeat: u32, meta: u32) -> Vec<u8> {
        let mut b = vec![0, action];
        b.put_u32(code);
        b.put_u32(repeat);
        b.put_u32(meta);
        b
    }
    pub fn key(code: u32) -> Vec<u8> {
        [
            Self::key_event(0, code, 0, 0),
            Self::key_event(1, code, 0, 0),
        ]
        .concat()
    }
    pub fn ascii(text: &str) -> Result<Vec<u8>> {
        ensure!(text.is_ascii(), "use clipboard for non-ASCII input");
        ensure!(text.len() <= 1 << 18, "text too large");
        let mut b = Vec::new();
        for chunk in text.as_bytes().chunks(300) {
            b.push(1);
            b.put_u32(chunk.len() as u32);
            b.extend_from_slice(chunk);
        }
        Ok(b)
    }
    pub fn touch(action: u8, finger: u8, x: u32, y: u32, w: u16, h: u16) -> Vec<u8> {
        let mut b = Vec::with_capacity(32);
        b.extend([2, action]);
        b.put_i64(-2 - i64::from(finger));
        b.put_u32(x);
        b.put_u32(y);
        b.put_u16(w);
        b.put_u16(h);
        b.put_u16(if action == 1 { 0 } else { u16::MAX });
        b.put_u64(0);
        b
    }
    pub fn back(action: u8) -> Vec<u8> {
        vec![4, action]
    }
    pub fn notifications() -> Vec<u8> {
        vec![5]
    }
    pub fn collapse() -> Vec<u8> {
        vec![7]
    }
    pub fn get_clipboard(copy_key: u8) -> Vec<u8> {
        vec![8, copy_key]
    }
    pub fn set_clipboard(sequence: i64, paste: bool, text: &str) -> Result<Vec<u8>> {
        ensure!(text.len() <= (1 << 18) - 14, "clipboard too large");
        let mut b = vec![9];
        b.put_i64(sequence);
        b.push(paste as u8);
        b.put_u32(text.len() as u32);
        b.extend_from_slice(text.as_bytes());
        Ok(b)
    }
    pub fn display_power(on: bool) -> Vec<u8> {
        vec![10, on as u8]
    }
    pub fn start_app(name: &str) -> Result<Vec<u8>> {
        ensure!(!name.is_empty(), "empty package");
        let mut b = vec![
            16,
            name.len().try_into().context("package exceeds 255 bytes")?,
        ];
        b.extend_from_slice(name.as_bytes());
        Ok(b)
    }
    pub fn reset_video() -> Vec<u8> {
        vec![17]
    }
    pub fn resize(w: u16, h: u16) -> Vec<u8> {
        let mut b = vec![21];
        b.put_u16(w);
        b.put_u16(h);
        b
    }
}

#[derive(Debug, PartialEq)]
pub enum DeviceMessage {
    Clipboard(String),
    Ack(i64),
    Uhid(u16, Vec<u8>),
}
impl DeviceMessage {
    pub async fn read(r: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        Ok(match r.read_u8().await? {
            0 => {
                let len = r.read_u32().await? as usize;
                ensure!(len <= (1 << 18) - 5, "invalid clipboard length");
                let mut b = vec![0; len];
                r.read_exact(&mut b).await?;
                Self::Clipboard(String::from_utf8(b)?)
            }
            1 => Self::Ack(r.read_i64().await?),
            2 => {
                let id = r.read_u16().await?;
                let mut b = vec![0; r.read_u16().await? as usize];
                r.read_exact(&mut b).await?;
                Self::Uhid(id, b)
            }
            tag => bail!("unknown device message {tag}"),
        })
    }
}

struct Pending {
    bytes: Vec<u8>,
    flushed: oneshot::Sender<std::io::Result<()>>,
}
struct Clipboard {
    gate: Arc<Mutex<()>>,
    seq: AtomicI64,
    ack: watch::Receiver<i64>,
    value: watch::Receiver<String>,
    reader: tokio::task::AbortHandle,
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        self.reader.abort()
    }
}

/// Each message is contiguous. Concurrent senders share a flush and each
/// receive its result. Failed writes terminate the stream without replay.
#[derive(Clone)]
pub struct ControlWriterActor {
    out: mpsc::Sender<Pending>,
    clipboard: Option<Arc<Clipboard>>,
}
impl ControlWriterActor {
    pub fn spawn(mut writer: impl AsyncWrite + Unpin + Send + 'static, capacity: usize) -> Self {
        let (out, mut queue) = mpsc::channel::<Pending>(capacity);
        tokio::spawn(async move {
            let mut batch = Vec::new();
            let mut bytes = Vec::new();
            while queue.recv_many(&mut batch, 32).await != 0 {
                bytes.clear();
                for p in &batch {
                    bytes.extend_from_slice(&p.bytes);
                }
                let result = async {
                    writer.write_all(&bytes).await?;
                    writer.flush().await
                }
                .await;
                for pending in batch.drain(..) {
                    let _ = pending.flushed.send(
                        result
                            .as_ref()
                            .map(|_| ())
                            .map_err(|err| std::io::Error::new(err.kind(), err.to_string())),
                    );
                }
                if result.is_err() {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });
        Self {
            out,
            clipboard: None,
        }
    }
    pub(crate) fn attach(
        &mut self,
        mut reader: impl AsyncRead + Unpin + Send + 'static,
        gate: Arc<Mutex<()>>,
    ) {
        let (ack_tx, ack) = watch::channel(0);
        let (value_tx, value) = watch::channel(String::new());
        let reader = tokio::spawn(async move {
            while let Ok(msg) = DeviceMessage::read(&mut reader).await {
                match msg {
                    DeviceMessage::Clipboard(text) => {
                        value_tx.send_replace(text);
                    }
                    DeviceMessage::Ack(id) => {
                        ack_tx.send_replace(id);
                    }
                    DeviceMessage::Uhid(_, _) => {}
                }
            }
        })
        .abort_handle();
        self.clipboard = Some(Arc::new(Clipboard {
            gate,
            seq: AtomicI64::new(1),
            ack,
            value,
            reader,
        }));
    }
    pub fn capacity(&self) -> usize {
        self.out.capacity()
    }
    pub async fn send(&self, bytes: Vec<u8>) -> Result<()> {
        ensure!(bytes.len() <= 512 * 1024, "control batch too large");
        let (flushed, rx) = oneshot::channel();
        self.out
            .send(Pending { bytes, flushed })
            .await
            .map_err(|_| anyhow::anyhow!("writer closed"))?;
        rx.await.context("writer stopped")??;
        Ok(())
    }
    async fn paste(&self, cb: &Clipboard, text: &str, paste: bool) -> Result<()> {
        let id = cb.seq.fetch_add(1, Ordering::Relaxed);
        let mut ack = cb.ack.clone();
        self.send(ControlProtocol::set_clipboard(id, paste, text)?)
            .await?;
        timeout(Duration::from_secs(3), ack.wait_for(|&n| n == id))
            .await
            .context("clipboard ACK timed out")??;
        Ok(())
    }
    pub async fn text(&self, text: &str, restore: bool) -> Result<()> {
        if text.is_ascii() {
            return self.send(ControlProtocol::ascii(text)?).await;
        }
        let cb = self
            .clipboard
            .as_ref()
            .context("clipboard reader unavailable")?;
        // Android shares a clipboard between displays on the same device.
        let _exclusive = cb.gate.lock().await;
        let previous = if restore {
            let mut value = cb.value.clone();
            value.mark_unchanged();
            self.send(ControlProtocol::get_clipboard(0)).await?;
            timeout(Duration::from_secs(3), value.changed())
                .await
                .context("clipboard read timed out")??;
            Some(value.borrow().clone())
        } else {
            None
        };
        self.paste(cb, text, true).await?;
        if let Some(old) = previous {
            self.paste(cb, &old, false).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ControlProtocol as P;
    #[test]
    fn packets() {
        assert_eq!(
            P::key_event(1, 66, 2, 3),
            [0, 1, 0, 0, 0, 66, 0, 0, 0, 2, 0, 0, 0, 3]
        );
        assert_eq!(P::key(4).len(), 28);
        assert_eq!(
            P::touch(2, 1, 305, 1, 320, 640),
            [
                2, 2, 255, 255, 255, 255, 255, 255, 255, 253, 0, 0, 1, 49, 0, 0, 0, 1, 1, 64, 2,
                128, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0
            ]
        );
        assert_eq!(&P::touch(1, 0, 0, 0, 1, 1)[22..], [0; 10]);
        assert_eq!(P::start_app("+a.b").unwrap(), b"\x10\x04+a.b");
        assert!(P::start_app(&"a".repeat(256)).is_err());
        assert_eq!(P::resize(800, 600), [21, 3, 32, 2, 88]);
        assert_eq!(P::back(1), [4, 1]);
        assert_eq!(P::notifications(), [5]);
        assert_eq!(P::collapse(), [7]);
        assert_eq!(P::get_clipboard(2), [8, 2]);
        assert_eq!(P::display_power(false), [10, 0]);
        assert_eq!(P::reset_video(), [17]);
        let bytes = P::ascii(&"s".repeat(301)).unwrap();
        assert_eq!(bytes.len(), 311);
        assert_eq!(&bytes[0..5], &[1, 0, 0, 1, 44]);
        assert_eq!(&bytes[305..], &[1, 0, 0, 0, 1, b's']);
        assert!(P::ascii("字").is_err());
    }

    #[tokio::test]
    async fn frame_boundaries() -> Result<()> {
        let mut input = &[
            2u8, 0, 2, 0, 2, 12, 13, 1, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 2, 65, 66, 0, 128, 0,
            0, 0,
        ][..];
        assert_eq!(
            DeviceMessage::read(&mut input).await?,
            DeviceMessage::Uhid(2, vec![12, 13])
        );
        assert_eq!(
            DeviceMessage::read(&mut input).await?,
            DeviceMessage::Ack(256)
        );
        assert_eq!(
            DeviceMessage::read(&mut input).await?,
            DeviceMessage::Clipboard("AB".into())
        );
        assert!(DeviceMessage::read(&mut input).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn paste_waits_for_matching_ack_and_restores() -> Result<()> {
        let (local, mut remote) = tokio::io::duplex(128);
        let (reader, writer) = tokio::io::split(local);
        let mut actor = ControlWriterActor::spawn(writer, 1);
        actor.attach(reader, Arc::default());
        let task = tokio::spawn(async move { actor.text("字", true).await });
        assert_eq!(remote.read_u16().await?, 0x0800);
        remote.write_all(&[0, 0, 0, 0, 3, b'o', b'l', b'd']).await?;
        let mut buf = [0; 17];
        remote.read_exact(&mut buf).await?;
        assert_eq!(buf[..], P::set_clipboard(1, true, "字")?);
        remote.write_all(&[1, 0, 0, 0, 0, 0, 0, 0, 9]).await?;
        assert!(
            timeout(Duration::from_millis(10), remote.read_u8())
                .await
                .is_err()
        );
        remote.write_all(&[1, 0, 0, 0, 0, 0, 0, 0, 1]).await?;
        remote.read_exact(&mut buf).await?;
        assert_eq!(buf[..], P::set_clipboard(2, false, "old")?);
        remote.write_all(&[1, 0, 0, 0, 0, 0, 0, 0, 2]).await?;
        task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn failed_writes_never_report_success() {
        let (out, rx) = tokio::io::duplex(1);
        let actor = ControlWriterActor::spawn(out, 1);
        drop(rx);
        assert!(actor.send(vec![7]).await.is_err());
        assert!(actor.send(vec![5]).await.is_err());
    }
}
