use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use multidrive_core::http_client;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use webrtc::{
    api::{
        APIBuilder, interceptor_registry::register_default_interceptors, media_engine::MediaEngine,
        setting_engine::SettingEngine,
    },
    data_channel::{RTCDataChannel, data_channel_init::RTCDataChannelInit},
    peer_connection::{
        RTCPeerConnection, peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription,
    },
    rtcp::payload_feedbacks::{
        full_intra_request::FullIntraRequest, picture_loss_indication::PictureLossIndication,
    },
    rtp_transceiver::{
        RTCPFeedback,
        rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType},
    },
    track::track_local::track_local_static_sample::TrackLocalStaticSample,
};

use super::LaneConfig;

pub const ENDPOINT: &str = "https://chatgpt.com/realtime/sd";

pub fn validate_model(model: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&model.len())
            && model
                .bytes()
                .enumerate()
                .all(|(i, b)| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || (i > 0 && matches!(b, b'-' | b'_'))),
        "invalid model slug"
    );
    Ok(())
}

/// Require both send tracks and an active SCTP transport in the answer.
pub fn validate_sdp(sdp: &str) -> Result<()> {
    let mut accepted = [false; 3];
    let mut current = None;
    let mut payloads = Vec::new();
    for line in sdp.lines() {
        if let Some(rest) = line.strip_prefix("m=") {
            let mut fields = rest.split_ascii_whitespace();
            current = match fields.next() {
                Some("audio") => Some(0),
                Some("video") => Some(1),
                Some("application") => Some(2),
                _ => None,
            };
            if fields.next().is_none_or(|port| port == "0") {
                current = None;
            }
            payloads = fields.skip(1).collect();
            if current == Some(2) {
                accepted[2] = payloads.contains(&"webrtc-datachannel");
            }
        } else if matches!(line, "a=inactive" | "a=sendonly") {
            if let Some(i) = current.take() {
                accepted[i] = false;
            }
        } else if let Some(i @ 0..=1) = current
            && let Some((pt, encoding)) = line
                .strip_prefix("a=rtpmap:")
                .and_then(|m| m.split_once(' '))
            && payloads.contains(&pt)
        {
            accepted[i] |= encoding
                .trim()
                .eq_ignore_ascii_case(["opus/48000/2", "H264/90000"][i]);
        }
    }
    ensure!(
        accepted.iter().all(|x| *x),
        "SDP must accept H264, Opus and an ordered data channel"
    );
    Ok(())
}

fn request_body(sdp: &str, model: Option<&str>) -> Result<Value> {
    let mut body = json!({
        "session":{"type":"skydive","computer":{"platform":"macos","reasoning_effort":"low",
            "drawing":{"supported":[]},"previews":[],"timing":{"client_action_freshness":1}}},
        "transport":{"type":"webrtc","sdp":sdp}
    });
    if let Some(model) = model {
        validate_model(model)?;
        body["session"]["model"] = json!(model);
    }
    Ok(body)
}

#[derive(Deserialize)]
struct Answer {
    session: Session,
    transport: Transport,
}
#[derive(Deserialize)]
struct Session {
    id: String,
}
#[derive(Deserialize)]
struct Transport {
    sdp: String,
}

async fn exchange(config: &LaneConfig, sdp: &str) -> Result<Answer> {
    let response = http_client()
        .post(&config.endpoint)
        .bearer_auth(&config.access_token)
        .header("ChatGPT-Account-ID", &config.account_id)
        .header("User-Agent", "Skydive/1.0 (macOS) SkydiveEvents/1")
        .header("OAI-Client-Version", "26.1212.21740")
        .header("X-Skydive-Preview", "1")
        .json(&request_body(sdp, config.model.as_deref())?)
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::CREATED,
        "Skydive negotiation failed ({})",
        response.status()
    );
    let answer: Answer = response.json().await?;
    ensure!(!answer.session.id.is_empty(), "empty session id");
    validate_sdp(&answer.transport.sdp)?;
    Ok(answer)
}

pub(crate) struct Peer {
    pc: Arc<RTCPeerConnection>,
    pub video: Arc<TrackLocalStaticSample>,
    pub audio: Arc<TrackLocalStaticSample>,
    pub dc: Arc<RTCDataChannel>,
    pub reset: Arc<Notify>,
    pub disconnected: CancellationToken,
    pub session_id: String,
}

impl Peer {
    pub async fn connect(config: &LaneConfig, inbox: mpsc::Sender<Bytes>) -> Result<Self> {
        if let Some(model) = &config.model {
            validate_model(model)?;
        }
        let url = reqwest::Url::parse(&config.endpoint)?;
        let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        ensure!(
            url.scheme() == "https" || (local && url.scheme() == "http"),
            "use HTTPS for non-loopback signaling"
        );

        let mut engine = MediaEngine::default();
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(local);
        let opus = RTCRtpCodecCapability {
            mime_type: "audio/opus".into(),
            clock_rate: 48000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
            ..Default::default()
        };
        let h264 = RTCRtpCodecCapability {
            mime_type: "video/H264".into(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                .into(),
            // The default NACK interceptor registers nack and nack pli.
            rtcp_feedback: vec![
                RTCPFeedback {
                    typ: "goog-remb".into(),
                    parameter: String::new(),
                },
                RTCPFeedback {
                    typ: "ccm".into(),
                    parameter: "fir".into(),
                },
            ],
        };
        for (capability, payload_type, kind) in [
            (opus.clone(), 111, RTPCodecType::Audio),
            (h264.clone(), 125, RTPCodecType::Video),
        ] {
            engine.register_codec(
                RTCRtpCodecParameters {
                    capability,
                    payload_type,
                    ..Default::default()
                },
                kind,
            )?;
        }
        let registry = register_default_interceptors(Default::default(), &mut engine)?;
        let api = APIBuilder::new()
            .with_media_engine(engine)
            .with_interceptor_registry(registry)
            .with_setting_engine(settings)
            .build();
        let pc = Arc::new(api.new_peer_connection(Default::default()).await?);
        let dc = pc
            .create_data_channel(
                "skydive_v1",
                Some(RTCDataChannelInit {
                    ordered: Some(true),
                    ..Default::default()
                }),
            )
            .await?;
        let track = |codec, kind: &str| {
            Arc::new(TrackLocalStaticSample::new(
                codec,
                kind.into(),
                "android".into(),
            ))
        };
        let mut peer = Self {
            pc,
            dc,
            video: track(h264, "display"),
            audio: track(opus, "audio"),
            disconnected: CancellationToken::new(),
            reset: Arc::new(Notify::new()),
            session_id: String::new(),
        };
        peer.session_id =
            tokio::time::timeout(Duration::from_secs(45), peer.negotiate(config, inbox))
                .await
                .context("timed out opening Skydive peer")??;
        Ok(peer)
    }

    async fn negotiate(&self, config: &LaneConfig, inbox: mpsc::Sender<Bytes>) -> Result<String> {
        let (opened, ready) = oneshot::channel();
        self.dc.on_open(Box::new(move || {
            Box::pin(async move {
                let _ = opened.send(());
            })
        }));
        self.dc.on_message(Box::new(move |message| {
            let tx = inbox.clone();
            Box::pin(async move {
                let _ = tx.send(message.data).await;
            })
        }));
        let closed = self.disconnected.clone();
        self.dc.on_close(Box::new(move || {
            closed.cancel();
            Box::pin(async {})
        }));
        let failed = self.disconnected.clone();
        self.pc
            .on_peer_connection_state_change(Box::new(move |state| {
                if matches!(
                    state,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    failed.cancel();
                }
                Box::pin(async {})
            }));
        for (track, video) in [(&self.audio, false), (&self.video, true)] {
            let sender = self.pc.add_track(track.clone()).await?;
            let reset = self.reset.clone();
            tokio::spawn(async move {
                while let Ok((packets, _)) = sender.read_rtcp().await {
                    if video
                        && packets.iter().any(|p| {
                            p.as_any().is::<PictureLossIndication>()
                                || p.as_any().is::<FullIntraRequest>()
                        })
                    {
                        reset.notify_one();
                    }
                }
            });
        }
        let offer = self.pc.create_offer(None).await?;
        let mut gathered = self.pc.gathering_complete_promise().await;
        self.pc.set_local_description(offer).await?;
        gathered.recv().await;
        let local = self
            .pc
            .local_description()
            .await
            .context("missing WebRTC offer")?;
        let answer = exchange(config, &local.sdp).await?;
        self.pc
            .set_remote_description(RTCSessionDescription::answer(answer.transport.sdp)?)
            .await?;
        tokio::select! {
            open=ready=>open?,
            _=self.disconnected.cancelled()=>anyhow::bail!("peer failed before opening data channel"),
        }
        Ok(answer.session.id)
    }

    pub async fn close(&self) -> Result<()> {
        self.pc.close().await?;
        Ok(())
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        // Also covers cancellation during gathering or the SDP exchange.
        if self.pc.connection_state() != RTCPeerConnectionState::Closed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let pc = self.pc.clone();
            runtime.spawn(async move {
                let _ = pc.close().await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_and_offer() {
        let body = request_body("offer", None).unwrap();
        assert!(body["session"].get("model").is_none());
        assert_eq!(body["transport"]["sdp"], "offer");
        for name in ["sd-fast", "sd-ultrafast", "custom_1"] {
            assert_eq!(
                request_body("", Some(name)).unwrap()["session"]["model"],
                name
            );
        }
        for name in ["", "A", "-model", "a.b", &"x".repeat(65)] {
            assert!(request_body("", Some(name)).is_err());
        }
    }

    #[test]
    fn answer_requires_active_tracks() {
        let answer = "m=audio 9 UDP/TLS/RTP/SAVPF 111\na=rtpmap:111 opus/48000/2\nm=video 9 UDP/TLS/RTP/SAVPF 125\na=rtpmap:125 H264/90000\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel";
        validate_sdp(answer).unwrap();
        for bad in [
            answer.replace("H264", "VP8"),
            answer.replace("video 9", "video 0"),
            answer.replace("opus", "AAC"),
            answer.replace(":125", ":100"),
            answer.replace("application", "disabled"),
        ] {
            assert!(validate_sdp(&bad).is_err());
        }
    }
}
