//! Pure, essence-independent RFC 8866 SDP session model.
//! Unknown attributes remain intact across parse and generate. This is a
//! transport subset, not a general SDP validator or a negotiation engine.
//! It accepts partial descriptions, a single time field and literal Internet
//! addresses. Unsupported line types and duplicate singletons are rejected
//! rather than lost. Only generate from parsed or trusted model fields.

use std::{fmt::Write as _, net::IpAddr};

/// Address family of an Internet SDP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressFamily {
    /// IPv4 address.
    Ip4,
    /// IPv6 address.
    Ip6,
}

impl AddressFamily {
    fn parse(token: &str) -> Result<Self, SdpError> {
        match token {
            "IP4" => Ok(Self::Ip4),
            "IP6" => Ok(Self::Ip6),
            _ => Err(SdpError),
        }
    }

    fn address(self, text: &str) -> Result<IpAddr, SdpError> {
        let ip: IpAddr = text.parse().map_err(|_| SdpError)?;
        if ip.is_ipv4() != (self == Self::Ip4) {
            return Err(SdpError);
        }
        Ok(ip)
    }

    fn token(self) -> &'static str {
        match self {
            Self::Ip4 => "IP4",
            Self::Ip6 => "IP6",
        }
    }
}

/// RFC 8866 connection address; IPv4 slash fields mean TTL and count, not CIDR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    /// Internet address family.
    pub family: AddressFamily,
    /// Destination address, without slash fields.
    pub address: String,
    /// IPv4 multicast time to live.
    pub ttl: Option<u8>,
    /// Multicast address count.
    pub count: Option<u32>,
}

impl Connection {
    fn parse(value: &str) -> Result<Self, SdpError> {
        let mut fields = value.split_ascii_whitespace();
        if fields.next() != Some("IN") {
            return Err(SdpError);
        }
        let family = AddressFamily::parse(fields.next().unwrap_or_default())?;
        let address_field = fields.next().ok_or(SdpError)?;
        if fields.next().is_some() {
            return Err(SdpError);
        }
        let mut parts = address_field.split('/');
        let address = parts.next().unwrap_or_default();
        let ip = family.address(address)?;
        let first = parts.next();
        let second = parts.next();
        if parts.next().is_some() || (second.is_some() && family == AddressFamily::Ip6) {
            return Err(SdpError);
        }
        let (ttl, count) = match family {
            AddressFamily::Ip4 => (
                first.map(number).transpose()?,
                second.map(number).transpose()?,
            ),
            AddressFamily::Ip6 => (None, first.map(number).transpose()?),
        };
        if count == Some(0) || (first.is_some() && !ip.is_multicast()) {
            return Err(SdpError);
        }
        Ok(Self {
            family,
            address: address.into(),
            ttl,
            count,
        })
    }

    fn render(&self) -> String {
        let mut result = format!("IN {} {}", self.family.token(), self.address);
        if let Some(ttl) = self.ttl {
            let _ = write!(result, "/{ttl}");
        }
        if let Some(count) = self.count {
            let _ = write!(result, "/{count}");
        }
        result
    }
}

/// Media transport protocol; payload type does not determine framing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proto {
    /// RTP audio/video profile.
    RtpAvp,
    /// Raw UDP transport.
    Udp,
    /// Another protocol token, preserved verbatim.
    Other(String),
}

impl Proto {
    fn parse(token: &str) -> Self {
        match token {
            "RTP/AVP" => Self::RtpAvp,
            "udp" | "UDP" => Self::Udp,
            other => Self::Other(other.into()),
        }
    }
    fn token(&self) -> &str {
        match self {
            Self::RtpAvp => "RTP/AVP",
            Self::Udp => "udp",
            Self::Other(s) => s,
        }
    }
}

/// RTP payload mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rtpmap {
    /// Payload type number.
    pub payload_type: u8,
    /// Encoding name.
    pub encoding: String,
    /// Clock rate, Hz.
    pub clock_rate: u32,
    /// Channel count, when specified.
    pub channels: Option<u8>,
}

/// RFC 4570 source-specific multicast filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFilter {
    /// True for include, false for exclude.
    pub include: bool,
    /// Address family.
    pub family: AddressFamily,
    /// Destination address.
    pub destination: String,
    /// Source addresses.
    pub sources: Vec<String>,
}

/// A media or session attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attribute {
    /// RTP payload mapping.
    Rtpmap(Rtpmap),
    /// Source-specific multicast filter.
    SourceFilter(SourceFilter),
    /// Packet duration in thousandths of a millisecond.
    Ptime(u32),
    /// RFC 7273 reference-clock locator.
    TsRefclk(String),
    /// RFC 7273 direct media-clock offset.
    Mediaclk(u32),
    /// Unrecognized attribute, retained verbatim.
    Other(String),
}

impl Attribute {
    fn parse(value: &str) -> Result<Self, SdpError> {
        let (key, _) = value.split_once(':').unwrap_or((value, ""));
        if !token(key) {
            return Err(SdpError);
        }
        if let Some(body) = value.strip_prefix("rtpmap:") {
            let (pt, encoding) = body.split_once(char::is_whitespace).ok_or(SdpError)?;
            let mut parts = encoding.trim().split('/');
            let name = parts.next().unwrap_or_default();
            let rate = parts.next().ok_or(SdpError)?;
            let channels = parts.next().map(number).transpose()?;
            let payload_type = number(pt)?;
            let clock_rate = number(rate)?;
            if payload_type > 127
                || clock_rate == 0
                || channels == Some(0)
                || !token(name)
                || parts.next().is_some()
            {
                return Err(SdpError);
            }
            return Ok(Self::Rtpmap(Rtpmap {
                payload_type,
                encoding: name.into(),
                clock_rate,
                channels,
            }));
        }
        if let Some(body) = value.strip_prefix("source-filter:") {
            let mut parts = body.split_ascii_whitespace();
            let include = match parts.next() {
                Some("incl") => true,
                Some("excl") => false,
                _ => return Err(SdpError),
            };
            if parts.next() != Some("IN") {
                return Err(SdpError);
            }
            let family = AddressFamily::parse(parts.next().unwrap_or_default())?;
            let destination = parts.next().ok_or(SdpError)?;
            if destination != "*" {
                family.address(destination)?;
            }
            let sources: Vec<_> = parts.map(str::to_owned).collect();
            for source in &sources {
                family.address(source)?;
            }
            if sources.is_empty() {
                return Err(SdpError);
            }
            return Ok(Self::SourceFilter(SourceFilter {
                include,
                family,
                destination: destination.into(),
                sources,
            }));
        }
        if let Some(body) = value.strip_prefix("ptime:") {
            let (whole, frac) = body.split_once('.').unwrap_or((body, ""));
            if body.ends_with('.') || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return Err(SdpError);
            }
            let whole: u32 = number(whole)?;
            let fraction: u32 = if frac.is_empty() {
                0
            } else {
                format!("{frac:0<3}").parse().map_err(|_| SdpError)?
            };
            return Ok(Self::Ptime(
                whole
                    .checked_mul(1000)
                    .and_then(|n| n.checked_add(fraction))
                    .ok_or(SdpError)?,
            ));
        }
        if let Some(body) = value.strip_prefix("ts-refclk:") {
            return Ok(Self::TsRefclk(body.into()));
        }
        if let Some(body) = value.strip_prefix("mediaclk:direct=") {
            return Ok(Self::Mediaclk(number(body)?));
        }
        Ok(Self::Other(value.into()))
    }

    fn render(&self) -> String {
        match self {
            Self::Rtpmap(r) => format!(
                "rtpmap:{} {}/{}{}",
                r.payload_type,
                r.encoding,
                r.clock_rate,
                r.channels.map_or_else(String::new, |n| format!("/{n}"))
            ),
            Self::SourceFilter(f) => format!(
                "source-filter: {} IN {} {} {}",
                if f.include { "incl" } else { "excl" },
                f.family.token(),
                f.destination,
                f.sources.join(" ")
            ),
            Self::Ptime(n) => {
                if n % 1000 == 0 {
                    format!("ptime:{}", n / 1000)
                } else {
                    format!("ptime:{}.{:03}", n / 1000, n % 1000)
                        .trim_end_matches('0')
                        .into()
                }
            }
            Self::TsRefclk(s) => format!("ts-refclk:{s}"),
            Self::Mediaclk(n) => format!("mediaclk:direct={n}"),
            Self::Other(s) => s.clone(),
        }
    }
}

/// One SDP media section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    /// Media kind, such as audio or video.
    pub kind: String,
    /// First destination port.
    pub port: u16,
    /// Optional number of ports.
    pub port_count: Option<u16>,
    /// Media transport protocol.
    pub proto: Proto,
    /// Format tokens (including RTP payload types).
    pub formats: Vec<String>,
    /// Optional description.
    pub information: Option<String>,
    /// Media-level connection override.
    pub connection: Option<Connection>,
    /// Media-level attributes.
    pub attributes: Vec<Attribute>,
}

/// A complete or partial SDP session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Session {
    /// SDP version.
    pub version: Option<String>,
    /// Origin line body.
    pub origin: Option<String>,
    /// Session name.
    pub name: Option<String>,
    /// Session information.
    pub information: Option<String>,
    /// Time description.
    pub time: Option<String>,
    /// Session-level connection.
    pub connection: Option<Connection>,
    /// Session-level attributes.
    pub attributes: Vec<Attribute>,
    /// Media sections.
    pub media: Vec<Media>,
}

/// The description is malformed, unsupported or outside the transport limits.
/// Never include an input field in diagnostics: attributes can contain secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid or unsupported SDP transport description")]
pub struct SdpError;

fn number<T: std::str::FromStr>(s: &str) -> Result<T, SdpError> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SdpError);
    }
    s.parse().map_err(|_| SdpError)
}

fn token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| matches!(b, 0x21 | 0x23..=0x27 | 0x2a..=0x2b | 0x2d..=0x2e | 0x30..=0x39 | 0x41..=0x5a | 0x5e..=0x7e))
}

fn set<T>(slot: &mut Option<T>, value: T) -> Result<(), SdpError> {
    if slot.is_some() {
        return Err(SdpError);
    }
    *slot = Some(value);
    Ok(())
}

fn parse_media(value: &str) -> Result<Media, SdpError> {
    let mut parts = value.split_ascii_whitespace();
    let kind = parts.next().ok_or(SdpError)?;
    let endpoint = parts.next().ok_or(SdpError)?;
    let (port, port_count) = match endpoint.split_once('/') {
        Some((port, count)) => (number(port)?, Some(number(count)?)),
        None => (number(endpoint)?, None),
    };
    let protocol = parts.next().ok_or(SdpError)?;
    let formats: Vec<_> = parts.map(str::to_owned).collect();
    if !token(kind)
        || port_count == Some(0)
        || !protocol.split('/').all(token)
        || formats.is_empty()
        || !formats.iter().all(|f| token(f))
    {
        return Err(SdpError);
    }
    Ok(Media {
        kind: kind.into(),
        port,
        port_count,
        proto: Proto::parse(protocol),
        formats,
        information: None,
        connection: None,
        attributes: vec![],
    })
}

const MAX_BYTES: usize = 64 * 1024;
const MAX_LINE: usize = 4096;

impl Session {
    /// Parse RFC 8866 lines, including a partial transport description.
    ///
    /// # Errors
    /// Rejects unsupported fields, malformed transport values and inputs over
    /// 64 KiB, 1024 lines, 4096 bytes per line or 64 media sections. The
    /// canonical CRLF representation must fit the same bounds.
    pub fn parse(text: &str) -> Result<Self, SdpError> {
        if text.is_empty() || text.len() > MAX_BYTES {
            return Err(SdpError);
        }
        let mut result = Self::default();
        for (i, line) in text.lines().enumerate() {
            if i >= 1024 || line.len() > MAX_LINE || line.contains(['\r', '\0']) {
                return Err(SdpError);
            }
            let (key, value) = line.split_once('=').ok_or(SdpError)?;
            if value.is_empty() {
                return Err(SdpError);
            }
            let media = result.media.last_mut();
            match key {
                "v" if media.is_none() && value == "0" => set(&mut result.version, value.into())?,
                "o" if media.is_none() => set(&mut result.origin, value.into())?,
                "s" if media.is_none() => set(&mut result.name, value.into())?,
                "t" if media.is_none() => set(&mut result.time, value.into())?,
                "i" => set(
                    media.map_or(&mut result.information, |m| &mut m.information),
                    value.into(),
                )?,
                "c" => set(
                    media.map_or(&mut result.connection, |m| &mut m.connection),
                    Connection::parse(value)?,
                )?,
                "a" => media
                    .map_or(&mut result.attributes, |m| &mut m.attributes)
                    .push(Attribute::parse(value)?),
                "m" if result.media.len() < 64 => result.media.push(parse_media(value)?),
                _ => return Err(SdpError),
            }
        }
        let wire = result.generate();
        if wire.len() > MAX_BYTES || wire.lines().any(|line| line.len() > MAX_LINE) {
            return Err(SdpError);
        }
        Ok(result)
    }

    /// Generate canonical RFC 8866 lines with CRLF delimiters.
    #[must_use]
    pub fn generate(&self) -> String {
        let mut lines = Vec::new();
        if let Some(v) = &self.version {
            lines.push(format!("v={v}"));
        }
        if let Some(v) = &self.origin {
            lines.push(format!("o={v}"));
        }
        if let Some(v) = &self.name {
            lines.push(format!("s={v}"));
        }
        if let Some(v) = &self.information {
            lines.push(format!("i={v}"));
        }
        if let Some(v) = &self.connection {
            lines.push(format!("c={}", v.render()));
        }
        if let Some(v) = &self.time {
            lines.push(format!("t={v}"));
        }
        for v in &self.attributes {
            lines.push(format!("a={}", v.render()));
        }
        for m in &self.media {
            lines.push(format!(
                "m={} {}{} {} {}",
                m.kind,
                m.port,
                m.port_count.map_or_else(String::new, |c| format!("/{c}")),
                m.proto.token(),
                m.formats.join(" ")
            ));
            if let Some(v) = &m.information {
                lines.push(format!("i={v}"));
            }
            if let Some(v) = &m.connection {
                lines.push(format!("c={}", v.render()));
            }
            for v in &m.attributes {
                lines.push(format!("a={}", v.render()));
            }
        }
        if lines.is_empty() {
            String::new()
        } else {
            format!("{}\r\n", lines.join("\r\n"))
        }
    }
}
