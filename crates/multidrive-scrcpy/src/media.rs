use anyhow::{Result, ensure};
use bytes::{Buf, Bytes, BytesMut};
use tokio::{io::AsyncReadExt, net::TcpStream};

#[derive(Debug, PartialEq)]
pub enum StreamPacket {
    Dimensions {
        width: u32,
        height: u32,
    },
    Config(Bytes),
    Frame {
        pts_us: u64,
        keyframe: bool,
        data: Bytes,
    },
}

/// The receive buffer survives cancellation during a fragmented TCP packet.
pub struct ScrcpyStreamParser {
    socket: TcpStream,
    pending: BytesMut,
    config: Bytes,
}
impl ScrcpyStreamParser {
    pub fn new(socket: TcpStream) -> Self {
        Self {
            socket,
            pending: BytesMut::with_capacity(16384),
            config: Bytes::new(),
        }
    }
    pub fn parameter_sets(&self) -> Bytes {
        self.config.clone()
    }
    async fn fill(&mut self, n: usize) -> Result<()> {
        while self.pending.len() < n {
            ensure!(
                self.socket.read_buf(&mut self.pending).await? > 0,
                "media stream closed"
            );
        }
        Ok(())
    }
    pub async fn next(&mut self) -> Result<StreamPacket> {
        self.fill(12).await?;
        let mut head = &self.pending[..12];
        let flags = head.get_u64();
        let size = head.get_u32();
        if flags >> 63 != 0 {
            let width = flags as u32;
            ensure!(
                (1..=65535).contains(&width) && (1..=65535).contains(&size),
                "invalid stream dimensions"
            );
            self.pending.advance(12);
            self.config = Bytes::new();
            return Ok(StreamPacket::Dimensions {
                width,
                height: size,
            });
        }
        ensure!(size <= 16 * 1024 * 1024, "oversize media packet");
        self.fill(size as usize + 12).await?;
        self.pending.advance(12);
        let data = self.pending.split_to(size as usize).freeze();
        if flags & (1 << 62) != 0 {
            self.config = data.clone();
            return Ok(StreamPacket::Config(data));
        }
        Ok(StreamPacket::Frame {
            pts_us: flags & ((1 << 61) - 1),
            keyframe: flags & (1 << 61) != 0,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScrcpySession;
    use tokio::{
        io::AsyncWriteExt,
        net::TcpListener,
        time::{Duration, timeout},
    };

    #[tokio::test]
    async fn negotiated_audio_and_fragmented_frames() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let task = tokio::spawn(async move { ScrcpySession::connect(port, true).await });
        let (mut v, _) = listener.accept().await?;
        v.write_u8(0).await?;
        let (mut a, _) = listener.accept().await?;
        let (_control, _) = listener.accept().await?;
        v.write_all(&[0; 64]).await?;
        v.write_all(b"h265").await?;
        a.write_all(b"opus").await?;
        let mut session = task.await??;
        assert_eq!(&session.codec, b"h265");
        a.write_u64(99).await?;
        a.write_u32(3).await?;
        a.write_all(&[248, 255, 254]).await?;
        assert_eq!(
            session.audio.as_mut().unwrap().next().await?,
            StreamPacket::Frame {
                pts_us: 99,
                keyframe: false,
                data: Bytes::from_static(&[248, 255, 254])
            }
        );
        v.write_u64(1 << 63 | 1 << 32 | 480).await?;
        v.write_u32(960).await?;
        let stream = &mut session.video;
        assert_eq!(
            stream.next().await?,
            StreamPacket::Dimensions {
                width: 480,
                height: 960
            }
        );
        v.write_u64(1 << 62).await?;
        v.write_u32(5).await?;
        v.write_all(&[0, 0, 0]).await?;
        assert!(
            timeout(Duration::from_millis(10), stream.next())
                .await
                .is_err()
        );
        v.write_all(&[1, 103]).await?;
        assert_eq!(
            stream.next().await?,
            StreamPacket::Config(Bytes::from_static(&[0, 0, 0, 1, 103]))
        );
        assert_eq!(stream.parameter_sets().len(), 5);
        v.write_u64(1 << 61 | 42).await?;
        v.write_u32(1).await?;
        v.write_u8(101).await?;
        assert_eq!(
            stream.next().await?,
            StreamPacket::Frame {
                pts_us: 42,
                keyframe: true,
                data: Bytes::from_static(&[101])
            }
        );
        v.write_u64(42).await?;
        v.write_u32(u32::MAX).await?;
        assert!(stream.next().await.is_err());
        Ok(())
    }
}
