//! RFC 8866 shared SDP model regression tests.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use multiview_input::sdp::{AddressFamily, Attribute, Proto, Session};

#[test]
fn unknown_attributes_keep_scope_order_repetition_and_value_whitespace() {
    let text = "s= \r\na=x-name:raw=value  \r\na=x-name:two\r\nm=application 0/2 X/ANC abc def\r\na=x-vendor:α β\t\r\nm=audio 5030 RTP/AVP 97\r\na=source-filter: excl IN IP4 239.1.2.3 192.0.2.4 192.0.2.5\r\n";
    let parsed = Session::parse(text).unwrap();
    assert_eq!(parsed.generate(), text);
    assert_eq!(Session::parse(&parsed.generate()).unwrap(), parsed);
    assert!(
        matches!(&parsed.media[1].attributes[0],Attribute::SourceFilter(f) if !f.include && f.sources.len()==2)
    );
}

#[test]
fn malformed_or_unrepresentable_input_never_silently_changes_meaning() {
    for line in [
        "",
        "bad line",
        "v=1",
        "s=x\ns=y",
        "a=x\rs=fake",
        "a=x\0",
        "a=",
        "a=bad name:secret",
        "b=AS:10",
        "t=0 0\nt=1 2",
        "m=audio 7 RTP/AVP 96\ns=late",
        "m=audio 7/ udp 1",
        "m=video 1/0 udp 33",
        "m=audio 65536 udp 96",
        "c=IN IP4 ::1",
        "c=IN IP4 239.1.1.1/256",
        "c=IN IP6 ff3e::1/0",
        "c=IN IP4 192.0.2.1/8",
        "a=source-filter: incl IN IP4 ff3e::1 192.0.2.1",
        "a=source-filter: incl IN IP6 ff3e::1 192.0.2.1",
        "a=source-filter: incl IN IP4 239.0.0.1",
        "a=rtpmap:128 L24/48000",
        "a=rtpmap:96 L24/0",
        "a=rtpmap:96 L24/48000/0",
        "a=ptime:1.",
        "a=ptime:4294967.296",
    ] {
        assert!(Session::parse(line).is_err(), "{line:?}");
    }
}

#[test]
fn applies_size_limits_to_input_and_canonical_wire_form() {
    // Exactly 64 KiB with LF; CRLF expansion would break a second parse.
    let full = format!("a=x:{}\n", "y".repeat(59)).repeat(1024);
    assert_eq!(full.len(), 65536);
    assert!(Session::parse(&full).is_err());
    let exact = format!("a=x:{}\r\n", "y".repeat(58)).repeat(1024);
    assert_eq!(Session::parse(&exact).unwrap().generate(), exact);
    let error = Session::parse("a=rtpmap:synthetic-private-field").unwrap_err();
    assert!(!format!("{error} {error:?}").contains("synthetic-private-field"));
    for text in [
        "a=x\n".repeat(1025),
        "m=audio 0 udp 0\n".repeat(65),
        format!("s={}", "x".repeat(4095)),
        "a=x\n".repeat(65536),
        format!(
            "a=source-filter:incl IN IP4 239.1.1.1 {}192.0.2.2",
            " ".repeat(4050)
        ),
    ] {
        assert!(Session::parse(&text).is_err(), "{} bytes", text.len());
    }
    let line = format!("s={}", "x".repeat(4094));
    let session = Session::parse(&line).unwrap();
    assert_eq!(Session::parse(&session.generate()).unwrap(), session);
}

#[test]
fn round_trip_audio_and_video_with_typed_fields() {
    let text = "v=0\r\no=- 1 2 IN IP6 2001:db8::1\r\ns=Program\r\ni=Live feed\r\nt=0 0\r\nc=IN IP6 ff3e::1/2\r\nm=video 5000 RTP/AVP 33\r\na=source-filter: incl IN IP6 ff3e::1 2001:db8::2\r\na=rtpmap:33 MP2T/90000\r\nm=audio 5004 RTP/AVP 98\r\na=rtpmap:98 L24/48000/2\r\na=ptime:0.125\r\na=ts-refclk:ptp=IEEE1588-2008:AA-BB-CC-DD-EE-FF-00-11:0\r\na=mediaclk:direct=7\r\n";
    let session = Session::parse(text).expect("valid SDP");
    assert_eq!(
        session.connection.as_ref().unwrap().family,
        AddressFamily::Ip6
    );
    assert_eq!(session.connection.as_ref().unwrap().count, Some(2));
    assert_eq!(session.media[0].proto, Proto::RtpAvp);
    assert!(matches!(
        session.media[1].attributes[1],
        Attribute::Ptime(125)
    ));
    assert_eq!(Session::parse(&session.generate()).unwrap(), session);
}

#[test]
fn udp_proto_and_unrecognized_attributes_round_trip() {
    let session = Session::parse("v=0\no=- 2 3 IN IP4 192.0.2.2\ns=UDP feed\nc=IN IP4 239.2.3.4/64\nt=0 0\nm=video 5000 udp 33\na=recvonly\na=tool:multiview\n").unwrap();
    assert_eq!(session.media[0].proto, Proto::Udp);
    assert_eq!(session.connection.as_ref().unwrap().ttl, Some(64));
    assert!(session
        .generate()
        .contains("c=IN IP4 239.2.3.4/64\r\nt=0 0\r\n"));
    assert_eq!(Session::parse(&session.generate()).unwrap(), session);
}

#[test]
fn ttl_is_not_a_cidr_mask_and_pt_33_does_not_require_rtpmap() {
    for rtpmap in ["", "a=rtpmap:33 MP2T/90000\n"] {
        let sdp = format!("v=0\no=- 1 1 IN IP4 192.0.2.1\ns=MPEG-TS\nt=0 0\nc=IN IP4 239.1.2.3/127/2\nm=video 5000 RTP/AVP 33\n{rtpmap}");
        let session = Session::parse(&sdp).unwrap();
        let connection = session.connection.as_ref().unwrap();
        assert_eq!(connection.address, "239.1.2.3");
        assert_eq!(connection.ttl, Some(127));
        assert_eq!(connection.count, Some(2));
        assert!(session.generate().contains("c=IN IP4 239.1.2.3/127/2\r\n"));
        assert_eq!(Session::parse(&session.generate()).unwrap(), session);
    }
}
