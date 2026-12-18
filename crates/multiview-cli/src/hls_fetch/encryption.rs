//! RFC 8216 identity AES-128, only on the existing segment I/O workers.
//! No cache across key declarations, snapshots or source lifetimes.
use super::{header_retry_after, Throttle, Unsupported, CALL_TIMEOUT};
use aws_lc_rs::cipher::{DecryptionContext, PaddedBlockDecryptingKey, UnboundCipherKey, AES_128};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use url::Url;
use zeroize::{Zeroize, Zeroizing};

#[derive(PartialEq)]
pub(super) struct Key {
    uri: Url,
    iv: Option<u128>,
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AES-128")
    }
}

const BAD: Unsupported = Unsupported::Feature("EXT-X-KEY");

// Quoted strings may contain commas; HLS has no quote escape syntax.
fn attribute(input: &str) -> Result<(&str, &str, &str), Unsupported> {
    let (name, rest) = input.split_once('=').ok_or(BAD)?;
    let len = if let Some(quoted) = rest.strip_prefix('"') {
        quoted.find('"').ok_or(BAD)? + 2
    } else {
        rest.find(',').unwrap_or(rest.len())
    };
    let (value, tail) = rest.split_at(len);
    let next = if tail.is_empty() {
        ""
    } else {
        tail.strip_prefix(',')
            .filter(|s| !s.is_empty())
            .ok_or(BAD)?
    };
    Ok((name, value, next))
}

pub(super) fn parse(line: &str, base: Option<&Url>) -> Result<Option<Arc<Key>>, Unsupported> {
    if line == "#EXT-X-KEY:METHOD=NONE" {
        return Ok(None);
    }
    let base = base.ok_or(BAD)?;
    let mut rest = line.strip_prefix("#EXT-X-KEY:").ok_or(BAD)?;
    let (mut method, mut identity, mut version) = (false, false, false);
    let mut uri = None;
    let mut iv = None;
    while !rest.is_empty() {
        let (name, value, next) = attribute(rest)?;
        rest = next;
        match (name, value) {
            ("METHOD", "AES-128") if !method => method = true,
            ("KEYFORMAT", "\"identity\"") if !identity => identity = true,
            ("KEYFORMATVERSIONS", "\"1\"") if !version => version = true,
            ("URI", _) if uri.is_none() => {
                let raw = value
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .ok_or(BAD)?;
                if raw.is_empty()
                    || raw.len() > 8192
                    || raw.bytes().any(|c| !c.is_ascii_graphic() || c == b'\\')
                {
                    return Err(BAD);
                }
                let url = base.join(raw).map_err(|_| BAD)?;
                // No arbitrary additional origin, cleartext key hop or redirects.
                let local = url.scheme() == "http"
                    && matches!(url.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback());
                if url.as_str().len() > 8192
                    || (url.scheme() != "https" && !local)
                    || url.origin() != base.origin()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.fragment().is_some()
                {
                    return Err(BAD);
                }
                uri = Some(url);
            }
            ("IV", _) if iv.is_none() => {
                let hex = value
                    .strip_prefix("0x")
                    .or_else(|| value.strip_prefix("0X"))
                    .ok_or(BAD)?;
                if hex.len() > 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(BAD);
                }
                iv = Some(u128::from_str_radix(hex, 16).map_err(|_| BAD)?);
            }
            _ => return Err(BAD),
        }
    }
    if !method {
        return Err(BAD);
    }
    Ok(Some(Arc::new(Key {
        uri: uri.ok_or(BAD)?,
        iv,
    })))
}

impl Key {
    fn fetch(
        &self,
        agent: &ureq::Agent,
        deadline: Instant,
        throttle: &Throttle,
    ) -> Result<Zeroizing<[u8; 16]>, &'static str> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || !throttle.remaining().is_zero() {
            return Err("key unavailable");
        }
        let resp = agent
            .get(self.uri.as_str())
            .header("Accept-Encoding", "identity")
            .config()
            .max_redirects(0)
            .timeout_global(Some(remaining.min(CALL_TIMEOUT)))
            .build()
            .call()
            .map_err(|_| "key transport")?;
        let status = resp.status().as_u16();
        if matches!(status, 429 | 503) {
            throttle.penalize(header_retry_after(&resp));
        }
        if status != 200
            || resp.headers().contains_key("content-range")
            || resp.headers().contains_key("content-encoding")
        {
            return Err("key response");
        }
        let mut key = Zeroizing::new([0u8; 16]);
        let mut reader = resp.into_body().into_reader();
        reader.read_exact(key.as_mut()).map_err(|_| "key length")?;
        let mut extra = Zeroizing::new([0u8; 1]);
        if reader.read(extra.as_mut()).map_err(|_| "key length")? != 0 {
            return Err("key length");
        }
        Ok(key)
    }

    pub(super) fn open(
        &self,
        agent: &ureq::Agent,
        seq: u64,
        bytes: &mut Vec<u8>,
        deadline: Instant,
        stop: &AtomicBool,
        throttle: &Throttle,
    ) -> Result<(), &'static str> {
        if bytes.is_empty() || bytes.len() % 16 != 0 || stop.load(Ordering::Acquire) {
            return Err("encrypted segment unavailable");
        }
        let key = self.fetch(agent, deadline, throttle)?;
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err("encrypted segment expired");
        }
        let iv = self.iv.unwrap_or(u128::from(seq)).to_be_bytes();
        let context = DecryptionContext::Iv128(iv.into());
        let result = UnboundCipherKey::new(&AES_128, key.as_ref())
            .and_then(PaddedBlockDecryptingKey::cbc_pkcs7)
            .and_then(|cipher| cipher.decrypt(bytes, context))
            .map(|plain| plain.len());
        let Ok(len) = result else {
            bytes.zeroize();
            return Err("encrypted segment invalid");
        };
        if let Some(tail) = bytes.get_mut(len..) {
            tail.zeroize();
        }
        bytes.truncate(len);
        if bytes.is_empty() {
            return Err("empty segment");
        }
        Ok(())
    }
}
