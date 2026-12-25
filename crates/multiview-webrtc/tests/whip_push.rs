//! Failing-first, **offline** tests for the `whip_push` **output client**
//! ([`multiview_webrtc::transport::WhipPushClient`], feature `native`, ADR-0049
//! §5.2).
//!
//! Multiview is the RFC 9725 client: it builds a **sendonly** offer with host
//! candidates + `a=setup:actpass`, the remote ingest answers, the client applies
//! the answer and sample-writes the program AUs. These prove the offer shape, the
//! offer→answer→connected lifecycle over the in-memory shuttle, that program AUs
//! drained from the [`EgressFeed`](multiview_webrtc::egress::EgressFeed) reach the
//! remote, and that the supervisor's backoff resets / grows on connect / drop —
//! all without a socket or a real WHIP origin.
#![cfg(feature = "native")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::time::Duration;

use multiview_webrtc::transport::{PushBackoff, WhipPushOffer};

#[test]
fn push_offer_is_sendonly_actpass_with_host_candidates() {
    // The client builds its own sendonly offer (no socket needed for the SDP).
    let offer = WhipPushOffer::create(
        &["[2001:db8::1]:8189".parse().unwrap()],
        /* audio */ true,
    )
    .expect("offer builds");
    assert!(
        offer.sdp.contains("a=sendonly"),
        "offer is sendonly:\n{}",
        offer.sdp
    );
    assert!(
        offer.sdp.contains("a=setup:actpass"),
        "offerer is actpass (answerer chooses DTLS role):\n{}",
        offer.sdp
    );
    assert!(offer.sdp.contains("m=video"), "video m-line present");
    assert!(
        offer.sdp.contains("m=audio"),
        "audio m-line present when audio=true"
    );
    assert!(
        offer.sdp.contains("typ host") && offer.sdp.contains("2001:db8::1"),
        "the host candidate is advertised (IPv6-first):\n{}",
        offer.sdp
    );
}

#[test]
fn push_offer_omits_audio_when_disabled() {
    let offer = WhipPushOffer::create(&["[2001:db8::1]:8189".parse().unwrap()], false)
        .expect("offer builds");
    assert!(offer.sdp.contains("m=video"));
    assert!(
        !offer.sdp.contains("m=audio"),
        "no audio m-line when audio=false:\n{}",
        offer.sdp
    );
}

#[test]
fn backoff_starts_low_grows_exponentially_and_caps() {
    let mut b = PushBackoff::new();
    let first = b.next_delay();
    assert!(first <= Duration::from_secs(1), "first retry is prompt");
    let second = b.next_delay();
    let third = b.next_delay();
    assert!(second > first, "backoff grows");
    assert!(third > second, "backoff keeps growing");
    // It is capped (never unbounded): many failures stay under the ceiling.
    for _ in 0..50 {
        let d = b.next_delay();
        assert!(
            d <= PushBackoff::MAX_DELAY,
            "backoff is capped at MAX_DELAY"
        );
    }
}

#[test]
fn backoff_resets_on_success() {
    let mut b = PushBackoff::new();
    let _ = b.next_delay();
    let _ = b.next_delay();
    let grown = b.next_delay();
    b.reset();
    let after_reset = b.next_delay();
    assert!(
        after_reset < grown,
        "a successful connect resets the backoff to its floor"
    );
}

/// A fake WHIP origin: a str0m answerer that answers the posted offer.
struct Origin {
    answer: std::sync::Mutex<Option<multiview_webrtc::transport::Session>>,
    addr: std::net::SocketAddr,
}

struct OriginRef(std::sync::Arc<Origin>);

impl multiview_webrtc::transport::WhipSignaller for OriginRef {
    fn post_offer(
        &self,
        offer_sdp: &str,
    ) -> multiview_webrtc::error::Result<multiview_webrtc::transport::WhipPushAnswer> {
        use multiview_webrtc::transport::{Session, SessionConfig};
        let mut origin = Session::new(&SessionConfig::ingest(), std::time::Instant::now());
        origin.add_host_candidate(self.0.addr)?;
        let answer_sdp = origin.accept_offer(offer_sdp)?;
        *self.0.answer.lock().unwrap() = Some(origin);
        Ok(multiview_webrtc::transport::WhipPushAnswer {
            answer_sdp,
            resource_url: None,
        })
    }
    fn delete_resource(&self, _resource_url: &str) {}
}

/// #1070 review: an output whose return pump is declared at registration
/// (the `produces_audio` flag set before the endpoint serves) offers audio on
/// its first connect, before any audio exists. The lane connects for real
/// (ICE, DTLS, SRTP over two loopback UDP sockets) with video only flowing;
/// the first Opus written later (the pump started with the engine) reaches
/// the origin on the same session, without a renegotiation.
#[tokio::test(flavor = "current_thread")]
async fn a_lane_connected_before_the_pump_starts_receives_its_first_opus() {
    use multiview_webrtc::egress::{egress_feed, EgressMedia, EgressSample};
    use multiview_webrtc::transport::{Egress, PushLane, WhipPushSpec};
    use multiview_webrtc::turn::TurnRelayDriver;
    use std::time::Instant;
    let lane_socket = tokio::net::UdpSocket::bind("[::1]:0").await.unwrap();
    let origin_socket = tokio::net::UdpSocket::bind("[::1]:0").await.unwrap();
    let (lane_addr, origin_addr) = (
        lane_socket.local_addr().unwrap(),
        origin_socket.local_addr().unwrap(),
    );
    let (sink, feed) = egress_feed();
    // Declared at registration: no audio sample exists yet.
    sink.set_produces_audio(true);
    let origin = std::sync::Arc::new(Origin {
        answer: std::sync::Mutex::new(None),
        addr: origin_addr,
    });
    let mut lane = PushLane::new(
        WhipPushSpec {
            feed,
            host_candidates: vec![lane_addr],
            tcp_candidates: Vec::new(),
        },
        Box::new(OriginRef(std::sync::Arc::clone(&origin))),
    );
    let mut turn =
        TurnRelayDriver::from_config(&multiview_webrtc::EndpointConfig::default(), Instant::now());
    let mut buf = vec![0_u8; 2048];
    let mut video_ts = 0_u32;
    let mut audio_ts = 0_u32;
    let mut audio_received = 0;
    let mut connected_at = None;
    for step in 0..3000 {
        let now = Instant::now();
        // Video from the start; the first Opus only once connected (the
        // pump starts with the engine, after the lane connected).
        if step % 10 == 0 {
            let mut au = vec![0x00_u8, 0x00, 0x00, 0x01, 0x65];
            au.extend(std::iter::repeat_n(0xAB_u8, 400));
            let _ = sink.push(EgressSample {
                media: EgressMedia::Video,
                rtp_timestamp: video_ts,
                keyframe: true,
                data: au,
                cast: None,
            });
            video_ts = video_ts.wrapping_add(3000);
            if connected_at.is_some() {
                let _ = sink.push(EgressSample {
                    media: EgressMedia::Audio,
                    rtp_timestamp: audio_ts,
                    keyframe: false,
                    data: vec![0xF8_u8; 80],
                    cast: None,
                });
                audio_ts = audio_ts.wrapping_add(960);
            }
        }
        lane.step(Egress::udp(&lane_socket), &mut turn, lane_addr, now)
            .await;
        while let Ok((n, src)) = lane_socket.try_recv_from(&mut buf) {
            lane.handle_inbound(src, lane_addr, &buf[..n], now);
        }
        let mut outbound = Vec::new();
        {
            let mut guard = origin.answer.lock().unwrap();
            if let Some(remote) = guard.as_mut() {
                while let Ok((n, src)) = origin_socket.try_recv_from(&mut buf) {
                    let _ = remote.handle_datagram(src, origin_addr, &buf[..n], now);
                }
                remote.handle_timeout(now).unwrap();
                while let Some((_, dst, bytes)) = remote.poll_transmit(now) {
                    outbound.push((dst, bytes));
                }
                if remote.is_connected() && connected_at.is_none() {
                    connected_at = Some(step);
                }
                // The origin is an ingest (RTP-mode) session: Opus rides the
                // 48 kHz clock, video 90 kHz; tell them by payload size.
                while let Some(pkt) = remote.take_received_rtp() {
                    if pkt.payload.len() == 80 && pkt.payload.iter().all(|b| *b == 0xF8) {
                        audio_received += 1;
                    }
                }
            }
        }
        for (dst, bytes) in outbound {
            let _ = origin_socket.send_to(&bytes, dst).await;
        }
        if audio_received >= 5 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert!(connected_at.is_some(), "the lane connected");
    assert!(
        audio_received >= 5,
        "the first Opus reaches the origin on the connected session ({audio_received})"
    );
}
