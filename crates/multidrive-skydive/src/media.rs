use anyhow::{Context, Result, ensure};
use bytes::{Bytes, BytesMut};
use multidrive_core::ViewportCell;
use multidrive_scrcpy::{ControlProtocol, ScrcpySession, ScrcpyStreamParser, StreamPacket};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};
use webrtc::media::Sample;

use crate::{Stats, actions::Device, peer::Peer};

/// Latest video access unit and associated parameter sets, with shared payloads.
/// Snapshot consumers can skip frames without blocking RTP output.
#[derive(Clone, Default)]
pub struct VideoSnapshot {
    pub sequence: u64,
    pub parameter_sets: Bytes,
    pub frame: Bytes,
    pub keyframe: bool,
    pub pts_us: u64,
}

#[derive(Default)]
pub(crate) struct VideoFeed {
    sequence: AtomicU64,
    pub latest: watch::Sender<VideoSnapshot>,
}

impl VideoFeed {
    fn publish(&self, mut snapshot: VideoSnapshot) {
        snapshot.sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        self.latest.send_replace(snapshot);
    }
}

pub(crate) async fn dimensions(session: &mut ScrcpySession) -> Result<(u16, u16)> {
    ensure!(&session.codec == b"h264", "Skydive requires H.264");
    match timeout(Duration::from_secs(15), session.video.next())
        .await
        .context("no initial dimensions")??
    {
        StreamPacket::Dimensions { width, height } => Ok((width.try_into()?, height.try_into()?)),
        _ => anyhow::bail!("expected initial stream dimensions"),
    }
}

fn sample(data: Bytes, duration: Duration) -> Sample {
    Sample {
        data,
        duration,
        ..Default::default()
    }
}

async fn audio(parser: Option<&mut ScrcpyStreamParser>, peer: &Peer) -> Result<()> {
    let period = Duration::from_millis(20);
    if let Some(parser) = parser {
        loop {
            if let StreamPacket::Frame { data, .. } = parser.next().await? {
                peer.audio.write_sample(&sample(data, period)).await?;
            }
        }
    }
    let mut tick = interval(period);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        peer.audio
            .write_sample(&sample(Bytes::from_static(&[0xf8, 0xff, 0xfe]), period))
            .await?;
    }
}

fn annex_b(config: &Bytes, data: Bytes, keyframe: bool) -> Bytes {
    if !keyframe || config.is_empty() {
        return data;
    }
    let mut out = BytesMut::with_capacity(config.len() + data.len());
    out.extend_from_slice(config);
    out.extend_from_slice(&data);
    out.freeze()
}

pub(crate) struct Bridge<'a> {
    pub peer: &'a Peer,
    pub devices: watch::Sender<Option<Device>>,
    pub feed: VideoFeed,
    pub viewport: Arc<ViewportCell>,
    pub stats: Stats,
}

impl Bridge<'_> {
    async fn video(
        &self,
        session: &mut ScrcpyStreamParser,
        control: multidrive_scrcpy::ControlWriterActor,
    ) -> Result<()> {
        let mut last_pts = None;
        let mut last_frame = Instant::now();
        let mut last_reset = None;
        let mut check = interval(Duration::from_secs(1));
        check.tick().await;
        self.peer.reset.notify_one();
        loop {
            let packet = tokio::select! {
                packet=session.next()=>Some(packet?),
                _=self.peer.reset.notified()=>None,
                _=check.tick()=>{
                    if last_frame.elapsed()<Duration::from_secs(2){continue;}
                    None
                }
            };
            match packet {
                None => {
                    if last_reset.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(350))
                    {
                        control.send(ControlProtocol::reset_video()).await?;
                        last_reset = Some(Instant::now());
                        last_frame = Instant::now();
                    }
                }
                Some(StreamPacket::Dimensions { width, height }) => {
                    self.viewport.update_video(width as u16, height as u16);
                    self.stats.update(|s| s.viewport = self.viewport.load());
                    self.feed.publish(VideoSnapshot::default());
                }
                Some(StreamPacket::Config(parameter_sets)) => {
                    self.feed.publish(VideoSnapshot {
                        parameter_sets,
                        ..Default::default()
                    });
                }
                Some(StreamPacket::Frame {
                    pts_us,
                    keyframe,
                    data,
                }) => {
                    last_frame = Instant::now();
                    let us = last_pts
                        .replace(pts_us)
                        .map(|last| pts_us.saturating_sub(last))
                        .unwrap_or(33333);
                    let parameter_sets = session.parameter_sets();
                    self.feed.publish(VideoSnapshot {
                        parameter_sets: parameter_sets.clone(),
                        frame: data.clone(),
                        keyframe,
                        pts_us,
                        ..Default::default()
                    });
                    let frame = sample(
                        annex_b(&parameter_sets, data, keyframe),
                        Duration::from_micros(us.clamp(1000, 1_000_000)),
                    );
                    self.peer.video.write_sample(&frame).await?;
                    self.stats.update(|s| {
                        s.frames += 1;
                        s.viewport = self.viewport.load();
                    });
                }
            }
        }
    }

    /// Replace only the Android side on transport failure. The peer, ledger,
    /// application command queue and session id survive the transition.
    pub async fn run<F, Fut>(&self, current: &mut Option<ScrcpySession>, source: F) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<ScrcpySession>>,
    {
        loop {
            let session = current.as_mut().context("Android stream unavailable")?;
            self.devices.send_replace(Some(Device {
                writer: session.control.clone(),
                display_id: session.display_id,
            }));
            let status = tokio::select! {
                result=self.video(&mut session.video,session.control.clone())=>result,
                result=audio(session.audio.as_mut(),self.peer)=>result,
            };
            self.devices.send_replace(None);
            shutdown(current).await?;
            self.feed.publish(VideoSnapshot::default());
            let failure = status.err().context("lost media connection")?;
            *current = Some(
                reconnect(&source, &self.viewport)
                    .await
                    .with_context(|| format!("scrcpy reconnect failed after {failure}"))?,
            );
            self.stats.update(|s| {
                s.reconnects += 1;
                s.viewport = self.viewport.load();
            });
        }
    }
}

pub(crate) async fn shutdown(current: &mut Option<ScrcpySession>) -> Result<()> {
    if let Some(mut session) = current.take() {
        session.shutdown().await?;
    }
    Ok(())
}

async fn reconnect<F, Fut>(source: &F, viewport: &ViewportCell) -> Result<ScrcpySession>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<ScrcpySession>>,
{
    let mut attempts = [100, 300, 900, 2700].into_iter().peekable();
    while let Some(delay) = attempts.next() {
        sleep(Duration::from_millis(delay)).await;
        let attempt = async {
            let mut fresh = source().await?;
            let (w, h) = dimensions(&mut fresh).await?;
            viewport.update_video(w, h);
            Ok::<_, anyhow::Error>(fresh)
        }
        .await;
        if attempt.is_ok() || attempts.peek().is_none() {
            return attempt;
        }
    }
    unreachable!("retry schedule is nonempty")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefix_idr_only() {
        let config = Bytes::from_static(b"\x00\x00\x01\x67abc\x00\x00\x01\x68d");
        let frame = Bytes::from_static(b"\x00\x00\x01\x65efg");
        assert_eq!(
            annex_b(&config, frame.clone(), true),
            [&config[..], &frame[..]].concat()
        );
        assert_eq!(
            annex_b(&config, frame.clone(), false).as_ptr(),
            frame.as_ptr()
        );
    }

    #[tokio::test]
    async fn reconnect_skips_incompatible_stream_and_retains_wire_geometry() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for codec in [b"h265", b"h264"] {
                let mut video = listener.accept().await.unwrap().0;
                video.write_u8(0).await.unwrap();
                let _control = listener.accept().await.unwrap();
                let mut header = vec![0; 64];
                header.extend(codec);
                header.extend(((1u64 << 63) | 1280).to_be_bytes());
                header.extend(720u32.to_be_bytes());
                video.write_all(&header).await.unwrap();
            }
        });
        let cell = ViewportCell::new(1920, 1080);
        cell.set_wire(640, 360);
        let mut active = Some(
            reconnect(&|| ScrcpySession::connect(port, false), &cell)
                .await
                .unwrap(),
        );
        assert_eq!(cell.load().map(320., 180.), (640, 360));
        assert_eq!(cell.load().display_width, 1920);
        shutdown(&mut active).await.unwrap();
        assert!(active.is_none());
        server.await.unwrap();
    }

    #[test]
    fn video_snapshot_is_coherent_for_lagging_readers() {
        let feed = VideoFeed::default();
        let rx = feed.latest.subscribe();
        for n in 1..=100u8 {
            feed.publish(VideoSnapshot {
                parameter_sets: Bytes::from(vec![n]),
                frame: Bytes::from(vec![n, 1]),
                ..Default::default()
            });
        }
        let snapshot = rx.borrow();
        assert_eq!(snapshot.sequence, 100);
        assert_eq!(snapshot.frame[0], snapshot.parameter_sets[0]);
    }
}
