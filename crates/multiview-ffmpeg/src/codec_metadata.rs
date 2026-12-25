//! Decoder descriptions from actual coded bytes, independent of packet framing.
//! Unsupported syntax fails closed; no requested profile or codec name is used.
use crate::idr::NalFraming;

/// Validated AVC decoder configuration and RFC 6381 codec token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvcDecoderConfig {
    /// RFC 6381 profile/compatibility/level from the SPS bytes.
    pub codec: String,
    /// `AVCDecoderConfigurationRecord`. Samples require four-byte NAL lengths.
    pub description: Vec<u8>,
}

const MAX_CONFIG: usize = 64 * 1024;

impl AvcDecoderConfig {
    /// Read a complete avcC record or Annex-B parameter sets from an opened encoder.
    #[must_use]
    pub fn from_extradata(bytes: &[u8]) -> Option<Self> {
        if bytes.first() != Some(&1) {
            return Self::from_annex_b(bytes, false);
        }
        if bytes.len() > MAX_CONFIG
            || bytes.len() < 7
            || bytes.get(4) != Some(&0xff)
            || bytes.get(5) != Some(&0xe1)
        {
            return None;
        }
        let mut offset = 6;
        let sps = record_nal(bytes, &mut offset)?;
        if *bytes.get(offset)? != 1 {
            return None;
        }
        offset += 1;
        let pps = record_nal(bytes, &mut offset)?;
        // High-profile extension fields are deliberately not guessed or discarded.
        let config = Self::from_sets(sps, pps)?;
        // Compare the complete canonical record, including high-profile fields.
        if offset > bytes.len() {
            return None;
        }
        (config.description == bytes).then_some(config)
    }

    /// Inspect one complete, bounded actual access unit. Require a closed IDR
    /// with matching PPS/SPS before admitting metadata from emitted bytes.
    #[must_use]
    pub fn from_initial_rap(bytes: &[u8]) -> Option<Self> {
        Self::from_annex_b(bytes, true)
    }

    fn from_annex_b(bytes: &[u8], require_idr: bool) -> Option<Self> {
        let nals = annex_b_nals(bytes)?;
        let mut sps = None;
        let mut pps = None;
        let mut slices = Vec::new();
        for nal in nals {
            let header = *nal.first()?;
            if header & 0x80 != 0 {
                return None;
            }
            match header & 31 {
                7 if sps.is_none() => sps = Some(nal),
                8 if pps.is_none() => pps = Some(nal),
                5 if header & 0x60 != 0 => slices.push(nal),
                6 | 9 | 12 => {}
                // Mixed VCL, duplicate/ambiguous parameter sets and HEVC fail closed.
                _ => return None,
            }
        }
        let sps = sps?;
        let pps = pps?;
        let (_, pps_id) = validate_sets(sps, pps)?;
        if require_idr && slices.is_empty() {
            return None;
        }
        for slice in slices {
            let rbsp = rbsp(slice.get(1..)?)?;
            let mut bits = Bits::new(&rbsp);
            bits.ue()?; // first_mb_in_slice
            if bits.ue()? % 5 != 2 || bits.ue()? != pps_id {
                return None;
            }
            // The full coded slice stays opaque; the decoder validates its entropy data.
            if bits.remaining() < 8 {
                return None;
            }
        }
        Self::from_sets(sps, pps)
    }

    fn from_sets(sps: &[u8], pps: &[u8]) -> Option<Self> {
        validate_sets(sps, pps)?;
        let &[profile, compatibility, level] = sps.get(1..4)? else {
            return None;
        };
        let mut description = vec![1, profile, compatibility, level, 0xff, 0xe1];
        description.extend_from_slice(&u16::try_from(sps.len()).ok()?.to_be_bytes());
        description.extend_from_slice(sps);
        description.push(1);
        description.extend_from_slice(&u16::try_from(pps.len()).ok()?.to_be_bytes());
        description.extend_from_slice(pps);
        if matches!(profile, 100 | 110 | 122 | 144) {
            let rbsp = rbsp(sps.get(1..)?)?;
            let mut bits = Bits::new(&rbsp);
            bits.read(24)?;
            bits.ue()?;
            let chroma = u8::try_from(bits.ue()?).ok()?;
            if chroma == 3 {
                bits.read(1)?;
            }
            let luma_depth = u8::try_from(bits.ue()?).ok()?;
            let chroma_depth = u8::try_from(bits.ue()?).ok()?;
            description.extend_from_slice(&[
                0xfc | chroma,
                0xf8 | luma_depth,
                0xf8 | chroma_depth,
                0,
            ]);
        }
        Some(Self {
            codec: format!("avc1.{profile:02X}{compatibility:02X}{level:02X}"),
            description,
        })
    }
}

fn record_nal<'a>(bytes: &'a [u8], offset: &mut usize) -> Option<&'a [u8]> {
    let length = usize::from(u16::from_be_bytes(
        bytes
            .get(*offset..offset.checked_add(2)?)?
            .try_into()
            .ok()?,
    ));
    *offset += 2;
    let nal = bytes.get(*offset..offset.checked_add(length)?)?;
    *offset += length;
    (!nal.is_empty()).then_some(nal)
}

/// Strict complete Annex-B walk. No prefix garbage, empty NAL or partial suffix.
fn annex_b_nals(bytes: &[u8]) -> Option<Vec<&[u8]>> {
    if bytes.is_empty() || bytes.len() > 4 * 1024 * 1024 {
        return None;
    }
    let prefix = |at: usize| -> Option<usize> {
        if bytes.get(at..at + 4) == Some(&[0, 0, 0, 1]) {
            Some(4)
        } else if bytes.get(at..at + 3) == Some(&[0, 0, 1]) {
            Some(3)
        } else {
            None
        }
    };
    let mut pos = prefix(0)?;
    let mut result = Vec::new();
    loop {
        let start = pos;
        while pos < bytes.len() && prefix(pos).is_none() {
            pos += 1;
        }
        let mut end = pos;
        while end > start && *bytes.get(end - 1)? == 0 {
            end -= 1;
        }
        if end == start || result.len() >= 128 {
            return None;
        }
        result.push(bytes.get(start..end)?);
        if pos == bytes.len() {
            break;
        }
        pos += prefix(pos)?;
    }
    Some(result)
}

fn rbsp(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut result = Vec::with_capacity(bytes.len());
    let mut zeros = 0;
    let mut pos = 0;
    while pos < bytes.len() {
        let b = *bytes.get(pos)?;
        if zeros >= 2 {
            if b == 3 {
                if *bytes.get(pos + 1)? > 3 {
                    return None;
                }
                zeros = 0;
                pos += 1;
                continue;
            }
            if b < 3 {
                return None;
            }
        }
        result.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
        pos += 1;
    }
    Some(result)
}

struct Bits<'a> {
    bytes: &'a [u8],
    pos: usize,
}
impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.bytes.len() * 8 - self.pos
    }
    fn read(&mut self, count: usize) -> Option<u32> {
        if count > 32 || self.remaining() < count {
            return None;
        }
        let mut value = 0;
        for _ in 0..count {
            let byte = *self.bytes.get(self.pos / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(value)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 30 {
                return None;
            }
        }
        Some(((1_u32 << zeros) - 1) + self.read(zeros)?)
    }
    fn se(&mut self) -> Option<i32> {
        let v = self.ue()?;
        Some(if v & 1 == 0 {
            -(i32::try_from(v / 2).ok()?)
        } else {
            i32::try_from(v / 2 + 1).ok()?
        })
    }
    fn trailing(&mut self) -> Option<()> {
        if self.read(1)? != 1 {
            return None;
        }
        while self.remaining() > 0 {
            if self.read(1)? != 0 {
                return None;
            }
        }
        Some(())
    }
}

fn validate_sets(sps: &[u8], pps: &[u8]) -> Option<(u32, u32)> {
    if sps.len() > MAX_CONFIG
        || pps.len() > MAX_CONFIG
        || sps.first()? & 0x60 == 0
        || pps.first()? & 0x60 == 0
        || sps.first()? & 0x9f != 7
        || pps.first()? & 0x9f != 8
    {
        return None;
    }
    let sps_id = validate_sps(sps)?;
    let pps_id = validate_pps(pps, sps_id)?;
    Some((sps_id, pps_id))
}

fn validate_sps(sps: &[u8]) -> Option<u32> {
    let s = rbsp(sps.get(1..)?)?;
    let mut b = Bits::new(&s);
    let profile = b.read(8)?;
    if b.read(8)? & 3 != 0 || b.read(8)? == 0 {
        return None;
    }
    let sps_id = b.ue()?;
    if sps_id > 31 {
        return None;
    }
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = b.ue()?;
        if chroma > 3 {
            return None;
        }
        if chroma == 3 {
            b.read(1)?;
        }
        if b.ue()? > 6 || b.ue()? > 6 {
            return None;
        }
        b.read(1)?;
        // Scaling matrices need a complete additional parser. Refuse, never guess.
        if b.read(1)? != 0 {
            return None;
        }
    } else if !matches!(profile, 66 | 77 | 88) {
        return None;
    }
    if b.ue()? > 12 {
        return None;
    }
    match b.ue()? {
        0 => {
            if b.ue()? > 12 {
                return None;
            }
        }
        1 => {
            b.read(1)?;
            b.se()?;
            b.se()?;
            let count = b.ue()?;
            if count > 255 {
                return None;
            }
            for _ in 0..count {
                b.se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    if b.ue()? > 16 {
        return None;
    }
    b.read(1)?;
    if b.ue()? > 65535 || b.ue()? > 65535 {
        return None;
    }
    if b.read(1)? == 0 {
        b.read(1)?;
    }
    b.read(1)?;
    if b.read(1)? != 0 {
        for _ in 0..4 {
            b.ue()?;
        }
    }
    if b.read(1)? != 0 {
        vui(&mut b)?;
    }
    b.trailing()?;
    Some(sps_id)
}

fn validate_pps(pps: &[u8], sps_id: u32) -> Option<u32> {
    let p = rbsp(pps.get(1..)?)?;
    let mut b = Bits::new(&p);
    let pps_id = b.ue()?;
    if pps_id > 255 || b.ue()? != sps_id {
        return None;
    }
    b.read(1)?;
    b.read(1)?;
    if b.ue()? != 0 {
        return None;
    } // slice groups unsupported
    if b.ue()? > 31 || b.ue()? > 31 {
        return None;
    }
    b.read(1)?;
    b.read(2)?;
    b.se()?;
    b.se()?;
    b.se()?;
    b.read(1)?;
    b.read(1)?;
    b.read(1)?;
    // Optional high-profile PPS extension: transform_8x8, scaling matrices, QP.
    if b.remaining() == 0 {
        return None;
    }
    if b.remaining() > 8 || (*b.bytes.get(b.pos / 8)? << (b.pos % 8)) != 0x80 {
        b.read(1)?;
        if b.read(1)? != 0 {
            return None;
        }
        b.se()?;
    }
    b.trailing()?;
    Some(pps_id)
}
fn hrd(b: &mut Bits<'_>) -> Option<()> {
    let count = b.ue()?;
    if count > 31 {
        return None;
    }
    b.read(8)?;
    for _ in 0..=count {
        b.ue()?;
        b.ue()?;
        b.read(1)?;
    }
    b.read(20)?;
    Some(())
}
fn vui(b: &mut Bits<'_>) -> Option<()> {
    if b.read(1)? != 0 && b.read(8)? == 255 {
        b.read(16)?;
        b.read(16)?;
    }
    if b.read(1)? != 0 {
        b.read(1)?;
    }
    if b.read(1)? != 0 {
        b.read(4)?;
        if b.read(1)? != 0 {
            b.read(24)?;
        }
    }
    if b.read(1)? != 0 {
        b.ue()?;
        b.ue()?;
    }
    if b.read(1)? != 0 {
        b.read(32)?;
        b.read(32)?;
        b.read(1)?;
    }
    let nal = b.read(1)? != 0;
    if nal {
        hrd(b)?;
    }
    let vcl = b.read(1)? != 0;
    if vcl {
        hrd(b)?;
    }
    if nal || vcl {
        b.read(1)?;
    }
    b.read(1)?;
    if b.read(1)? != 0 {
        b.read(1)?;
        for _ in 0..6 {
            b.ue()?;
        }
    }
    Some(())
}

/// Validated HEVC decoder configuration and RFC 6381 / ISO 14496-15 codec token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HevcDecoderConfig {
    /// `hvc1.<space><profile>.<compat>.<tier><level>.<constraints>` from the SPS.
    pub codec: String,
    /// `HEVCDecoderConfigurationRecord` (`hvcC`): VPS, SPS and PPS arrays.
    /// Samples require four-byte NAL lengths.
    pub description: Vec<u8>,
}

/// The `profile_tier_level` general fields and the SPS fields `hvcC` repeats.
struct HevcSps {
    /// `general_profile_space`, `general_tier_flag`, `general_profile_idc`.
    profile_byte: u8,
    compatibility: u32,
    /// 48 bits of general constraint indicator flags.
    constraints: [u8; 6],
    level: u8,
    max_sub_layers: u8,
    temporal_id_nested: bool,
    chroma_format: u8,
    luma_depth: u8,
    chroma_depth: u8,
    width: u32,
    height: u32,
}

impl HevcDecoderConfig {
    /// Read a complete `hvcC` record or Annex-B VPS/SPS/PPS from an opened encoder.
    #[must_use]
    pub fn from_extradata(bytes: &[u8]) -> Option<Self> {
        if bytes.first() != Some(&1) {
            return Self::from_annex_b(bytes, false);
        }
        if bytes.len() > MAX_CONFIG || bytes.len() < 23 {
            return None;
        }
        let mut offset = 23;
        let mut sets: [Option<&[u8]>; 3] = [None, None, None];
        for _ in 0..*bytes.get(22)? {
            let kind = bytes.get(offset)? & 0x3f;
            let count = u16::from_be_bytes(bytes.get(offset + 1..offset + 3)?.try_into().ok()?);
            offset += 3;
            let slot = sets.get_mut(usize::from(kind.checked_sub(32)?))?;
            if count != 1 || slot.is_some() {
                return None;
            }
            *slot = Some(record_nal(bytes, &mut offset)?);
        }
        let [Some(vps), Some(sps), Some(pps)] = sets else {
            return None;
        };
        let config = Self::from_sets(vps, sps, pps)?;
        (offset == bytes.len() && config.description == bytes).then_some(config)
    }

    /// Inspect one complete, bounded actual access unit. Require IDR slices
    /// (a closed-GOP random-access point) with one VPS, SPS and PPS.
    #[must_use]
    pub fn from_initial_rap(bytes: &[u8]) -> Option<Self> {
        Self::from_annex_b(bytes, true)
    }

    fn from_annex_b(bytes: &[u8], require_idr: bool) -> Option<Self> {
        let nals = annex_b_nals(bytes)?;
        let (mut vps, mut sps, mut pps) = (None, None, None);
        let mut idr = false;
        for nal in nals {
            match hevc_nal_header_type(nal)? {
                32 if vps.is_none() => vps = Some(nal),
                33 if sps.is_none() => sps = Some(nal),
                34 if pps.is_none() => pps = Some(nal),
                // IDR_W_RADL, IDR_N_LP: a closed-GOP random-access point.
                19 | 20 => idr = true,
                // AUD, prefix/suffix SEI.
                35 | 39 | 40 => {}
                // Other VCL (a CRA, a delta), duplicate sets: fail closed.
                _ => return None,
            }
        }
        if require_idr && !idr {
            return None;
        }
        Self::from_sets(vps?, sps?, pps?)
    }

    fn from_sets(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Self> {
        // Each set must carry the NAL type of its array (VPS 32, SPS 33, PPS 34)
        // in a well-formed single-layer header.
        if [(32_u8, vps), (33, sps), (34, pps)]
            .iter()
            .any(|&(kind, nal)| {
                nal.len() < 3 || nal.len() > MAX_CONFIG || hevc_nal_header_type(nal) != Some(kind)
            })
        {
            return None;
        }
        let info = parse_hevc_sps(sps)?;
        let mut description = Vec::with_capacity(23 + 15 + vps.len() + sps.len() + pps.len());
        description.push(1);
        description.push(info.profile_byte);
        description.extend_from_slice(&info.compatibility.to_be_bytes());
        description.extend_from_slice(&info.constraints);
        description.push(info.level);
        description.extend_from_slice(&[0xf0, 0x00]); // min_spatial_segmentation_idc = 0
        description.push(0xfc); // parallelismType = 0 (unknown)
        description.push(0xfc | info.chroma_format);
        description.push(0xf8 | info.luma_depth);
        description.push(0xf8 | info.chroma_depth);
        description.extend_from_slice(&[0, 0]); // avgFrameRate unknown
                                                // constantFrameRate 0, numTemporalLayers, temporalIdNested, lengthSizeMinusOne 3.
        description
            .push(((info.max_sub_layers & 7) << 3) | (u8::from(info.temporal_id_nested) << 2) | 3);
        description.push(3);
        for (kind, nal) in [(32_u8, vps), (33, sps), (34, pps)] {
            description.push(0x80 | kind); // array_completeness
            description.extend_from_slice(&1_u16.to_be_bytes());
            description.extend_from_slice(&u16::try_from(nal.len()).ok()?.to_be_bytes());
            description.extend_from_slice(nal);
        }
        Some(Self {
            codec: hevc_codec_string(&info),
            description,
        })
    }
}

/// The `nal_unit_type` of a well-formed single-layer HEVC NAL unit: a two-byte
/// header with `forbidden_zero_bit` clear, `nuh_layer_id` 0 and
/// `nuh_temporal_id_plus1` at least 1. `None` for any other bytes.
fn hevc_nal_header_type(nal: &[u8]) -> Option<u8> {
    let header = u16::from_be_bytes(nal.get(..2)?.try_into().ok()?);
    if header & 0x8000 != 0 || header & 0x01f8 != 0 || header.trailing_zeros() >= 3 {
        return None;
    }
    u8::try_from((header >> 9) & 0x3f).ok()
}

/// `hvc1.` codec string (ISO/IEC 14496-15 Annex E): profile space letter and
/// profile, the compatibility flags bit-reversed in hex, tier and level, and
/// the constraint bytes without trailing zero bytes.
fn hevc_codec_string(info: &HevcSps) -> String {
    use std::fmt::Write as _;
    let space = match info.profile_byte >> 6 {
        1 => "A",
        2 => "B",
        3 => "C",
        _ => "",
    };
    let mut codec = format!(
        "hvc1.{space}{}.{:X}.{}{}",
        info.profile_byte & 0x1f,
        info.compatibility.reverse_bits(),
        if info.profile_byte & 0x20 == 0 {
            'L'
        } else {
            'H'
        },
        info.level
    );
    let used = info
        .constraints
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |last| last + 1);
    for byte in info.constraints.iter().take(used) {
        let _ = write!(codec, ".{byte:X}");
    }
    codec
}

fn parse_hevc_sps(sps: &[u8]) -> Option<HevcSps> {
    let rbsp = rbsp(sps.get(2..)?)?;
    let mut b = Bits::new(&rbsp);
    b.read(4)?; // sps_video_parameter_set_id
    let max_sub_layers = u8::try_from(b.read(3)?).ok()? + 1;
    let temporal_id_nested = b.read(1)? == 1;
    let profile_byte = u8::try_from(b.read(8)?).ok()?;
    let compatibility = b.read(32)?;
    let mut constraints = [0_u8; 6];
    for byte in &mut constraints {
        *byte = u8::try_from(b.read(8)?).ok()?;
    }
    let level = u8::try_from(b.read(8)?).ok()?;
    // Sub-layer profile/level presence flags, then their bounded payloads.
    let mut present = Vec::new();
    for _ in 1..max_sub_layers {
        present.push((b.read(1)? == 1, b.read(1)? == 1));
    }
    if max_sub_layers > 1 {
        for _ in max_sub_layers..9 {
            b.read(2)?; // reserved_zero_2bits
        }
    }
    for (profile, level) in present {
        if profile {
            b.read(32)?;
            b.read(32)?;
            b.read(24)?;
        }
        if level {
            b.read(8)?;
        }
    }
    if b.ue()? > 15 {
        return None; // sps_seq_parameter_set_id
    }
    let chroma_format = u8::try_from(b.ue()?).ok().filter(|c| *c <= 3)?;
    if chroma_format == 3 {
        b.read(1)?; // separate_colour_plane_flag
    }
    let (width, height) = (b.ue()?, b.ue()?);
    if width == 0 || height == 0 {
        return None;
    }
    if b.read(1)? == 1 {
        for _ in 0..4 {
            b.ue()?; // conformance window offsets
        }
    }
    let luma_depth = u8::try_from(b.ue()?).ok().filter(|d| *d <= 8)?;
    let chroma_depth = u8::try_from(b.ue()?).ok().filter(|d| *d <= 8)?;
    if profile_byte.trailing_zeros() >= 5 || level == 0 {
        return None;
    }
    Some(HevcSps {
        profile_byte,
        compatibility,
        constraints,
        level,
        max_sub_layers,
        temporal_id_nested,
        chroma_format,
        luma_depth,
        chroma_depth,
        width,
        height,
    })
}

/// The facts of a coded video sequence that a hardware decoder allocates its
/// surfaces for. A decoder made for one picture shape cannot be relied on for
/// another (#1057).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureShape {
    /// Coded width in luma samples, before cropping.
    pub width: u32,
    /// Coded height in luma samples, before cropping.
    pub height: u32,
    chroma_format: u32,
    luma_depth: u32,
}

impl PictureShape {
    /// The widths and heights that count. A header outside them is damaged or
    /// hostile: the engine allocates no larger frame.
    const SIDES: std::ops::RangeInclusive<u32> = 1..=16_384;

    /// The shape an Annex-B H.264 or HEVC access unit, or an MPEG-2 one,
    /// declares. `None` when it carries no (readable) sequence header.
    #[must_use]
    pub fn of(au: &[u8], codec: ShapeCodec) -> Option<Self> {
        Self::declared(au, codec).filter(|shape| {
            Self::SIDES.contains(&shape.width) && Self::SIDES.contains(&shape.height)
        })
    }

    fn declared(au: &[u8], codec: ShapeCodec) -> Option<Self> {
        match codec {
            ShapeCodec::H264 => {
                h264_shape(crate::idr::h264_nal_of_type(au, NalFraming::AnnexB, 7)?)
            }
            ShapeCodec::Hevc => {
                let sets =
                    crate::idr::parameter_sets(au, crate::idr::CodecKind::Hevc, NalFraming::AnnexB);
                let sps = parse_hevc_sps(
                    sets.into_iter()
                        .find(|nal| hevc_nal_header_type(nal) == Some(33))?,
                )?;
                Some(Self {
                    width: sps.width,
                    height: sps.height,
                    chroma_format: u32::from(sps.chroma_format),
                    luma_depth: u32::from(sps.luma_depth),
                })
            }
            ShapeCodec::Mpeg2 => {
                let mut bits = Bits::new(crate::idr::mpeg2_sequence_header(au)?.get(4..)?);
                Some(Self {
                    width: bits.read(12)?,
                    height: bits.read(12)?,
                    chroma_format: 1,
                    luma_depth: 0,
                })
            }
        }
    }
}

// The same limit, which this module cannot name in a build without `ffmpeg`.
#[cfg(feature = "ffmpeg")]
const _: () = assert!(*PictureShape::SIDES.end() == crate::frame::MAX_FRAME_DIMENSION);

/// The codecs [`PictureShape`] can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeCodec {
    /// H.264 in Annex-B framing.
    H264,
    /// HEVC in Annex-B framing.
    Hevc,
    /// MPEG-2 video.
    Mpeg2,
}

/// Read an H.264 SPS up to its picture size. Unlike [`validate_sps`] this
/// steps over scaling matrices, which broadcast encoders do send.
fn h264_shape(sps: &[u8]) -> Option<PictureShape> {
    if sps.len() > MAX_CONFIG {
        return None;
    }
    // Zero bytes may follow a NAL unit; they are not part of it.
    let end = sps.iter().rposition(|byte| *byte != 0)? + 1;
    let bytes = rbsp(sps.get(1..end)?)?;
    let mut b = Bits::new(&bytes);
    let profile = b.read(8)?;
    b.read(16)?; // constraint flags, level
    b.ue()?; // seq_parameter_set_id
    let (mut chroma_format, mut luma_depth) = (1, 0);
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format = b.ue()?;
        if chroma_format == 3 {
            b.read(1)?;
        }
        luma_depth = b.ue()?;
        b.ue()?; // chroma depth
        b.read(1)?;
        if b.read(1)? != 0 {
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for list in 0..lists {
                if b.read(1)? != 0 {
                    skip_scaling_list(&mut b, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.read(1)?;
            b.se()?;
            b.se()?;
            for _ in 0..b.ue().filter(|count| *count <= 255)? {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames: may vary at one size
    b.read(1)?;
    let width = b.ue()?.checked_add(1)?.checked_mul(16)?;
    let map_units = b.ue()?.checked_add(1)?;
    let units_per_frame = 2 - b.read(1)?; // frame_mbs_only_flag
    Some(PictureShape {
        width,
        height: map_units.checked_mul(16)?.checked_mul(units_per_frame)?,
        chroma_format,
        luma_depth,
    })
}

fn skip_scaling_list(b: &mut Bits<'_>, size: u32) -> Option<()> {
    let (mut last, mut next) = (8_i32, 8_i32);
    for _ in 0..size {
        if next != 0 {
            next = last.checked_add(b.se()?)?.rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// Actual description sample framing, not the framing of an encoder packet.
#[must_use]
pub fn avc_description_framing() -> NalFraming {
    NalFraming::LengthPrefixed { nal_length_size: 4 }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn real_rap() -> Vec<u8> {
        include_bytes!("../test-fixtures/codec-metadata/libx264-64x64-idr.h264").to_vec()
    }

    /// Writes SPS fields for the shape tests.
    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        used: usize,
    }
    impl BitWriter {
        fn bits(&mut self, value: u32, count: usize) -> &mut Self {
            for shift in (0..count).rev() {
                if self.used % 8 == 0 {
                    self.bytes.push(0);
                }
                if (value >> shift) & 1 == 1 {
                    if let Some(byte) = self.bytes.last_mut() {
                        *byte |= 0x80 >> (self.used % 8);
                    }
                }
                self.used += 1;
            }
            self
        }
        fn ue(&mut self, value: u32) -> &mut Self {
            let width = usize::try_from((value + 1).ilog2()).unwrap_or(0);
            self.bits(0, width).bits(value + 1, width + 1)
        }
    }

    /// An access unit with a High profile SPS of `mbs` macroblocks.
    fn high_profile_au(mbs: (u32, u32), scaling: bool, interlaced: bool) -> Vec<u8> {
        sps_au(mbs, scaling, interlaced, 4)
    }
    fn sps_au(mbs: (u32, u32), scaling: bool, interlaced: bool, references: u32) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.bits(100, 8).bits(0, 8).bits(31, 8).ue(0);
        w.ue(1).ue(0).ue(0).bits(0, 1).bits(u32::from(scaling), 1);
        if scaling {
            // One 4x4 list that ends early (8 - 1 - 7 = 0: the rest repeats),
            // then one 8x8 list sent in full.
            w.bits(1, 1).ue(2).ue(14);
            w.bits(0, 5);
            w.bits(1, 1);
            for _ in 0..64 {
                w.ue(1);
            }
            w.bits(0, 1);
        }
        w.ue(0).ue(0).ue(0).ue(references).bits(0, 1);
        let map_units = if interlaced { mbs.1 / 2 } else { mbs.1 };
        w.ue(mbs.0 - 1).ue(map_units - 1);
        w.bits(u32::from(!interlaced), 1).bits(0, 1);
        w.bits(1, 1).bits(0, 2).bits(1, 1);
        let mut au = vec![0, 0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 0x67];
        let mut zeros = 0;
        for byte in w.bytes {
            if zeros >= 2 && byte <= 3 {
                au.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            au.push(byte);
        }
        au.extend([0, 0, 1, 0x65, 0x88, 0x80]);
        au
    }

    fn size(au: &[u8], codec: ShapeCodec) -> Option<(u32, u32)> {
        PictureShape::of(au, codec).map(|shape| (shape.width, shape.height))
    }

    #[test]
    fn picture_shape_reads_the_coded_size() {
        assert_eq!(size(&real_rap(), ShapeCodec::H264), Some((64, 64)));
        // The two sizes of the #1057 ad breaks: 1216x684 is coded as 1216x688.
        for scaling in [false, true] {
            let small = high_profile_au((76, 43), scaling, false);
            let large = high_profile_au((80, 45), scaling, false);
            assert_eq!(size(&small, ShapeCodec::H264), Some((1216, 688)));
            assert_eq!(size(&large, ShapeCodec::H264), Some((1280, 720)));
        }
        let interlaced = high_profile_au((120, 68), false, true);
        assert_eq!(size(&interlaced, ShapeCodec::H264), Some((1920, 1088)));
        let mpeg2 = [0, 0, 1, 0xb3, 0x2d, 0x02, 0x40, 0x33, 0, 0, 1, 0];
        assert_eq!(size(&mpeg2, ShapeCodec::Mpeg2), Some((720, 576)));
    }

    /// Encoders may change this at every keyframe. It must not cost a new
    /// decoder each time.
    #[test]
    fn picture_shape_ignores_the_number_of_reference_frames() {
        let shape =
            |refs| PictureShape::of(&sps_au((80, 45), false, false, refs), ShapeCodec::H264);
        assert!(shape(1).is_some());
        assert_eq!(shape(1), shape(4));
    }

    /// A damaged or hostile header can claim any size. It must not cost a new
    /// decoder, or be taken for the size of the source.
    #[test]
    fn picture_shape_refuses_a_size_no_frame_has() {
        let of = |mbs| size(&sps_au(mbs, false, false, 1), ShapeCodec::H264);
        assert_eq!(of((1_024, 1_024)), Some((16_384, 16_384)));
        for mbs in [(1_025, 45), (80, 1_025), (60_000, 60_000)] {
            assert_eq!(of(mbs), None, "{mbs:?} macroblocks");
        }
        let mpeg2 = |sides: [u8; 3]| {
            let header = [
                0, 0, 1, 0xb3, sides[0], sides[1], sides[2], 0x33, 0, 0, 1, 0,
            ];
            size(&header, ShapeCodec::Mpeg2)
        };
        assert_eq!(mpeg2([0, 0, 0]), None);
        // A strip one macroblock high or wide is small, but real.
        assert_eq!(of((80, 1)), Some((1_280, 16)));
        assert_eq!(of((1, 45)), Some((16, 720)));
        assert_eq!(mpeg2([0x2d, 0x00, 0x10]), Some((720, 16)));
    }

    #[test]
    fn picture_shape_is_absent_without_a_readable_header() {
        for codec in [ShapeCodec::H264, ShapeCodec::Hevc, ShapeCodec::Mpeg2] {
            assert_eq!(PictureShape::of(&[], codec), None);
            assert_eq!(PictureShape::of(&[0, 0, 0, 1, 0x65, 0x88], codec), None);
        }
        let au = high_profile_au((80, 45), true, false);
        for len in 0..24 {
            assert_eq!(
                PictureShape::of(au.get(..len).unwrap_or(&[]), ShapeCodec::H264),
                None
            );
        }
    }

    #[cfg(all(feature = "ffmpeg", feature = "gpl-codecs"))]
    #[test]
    fn native_libx264_encoder_emission_yields_actual_decoder_metadata() {
        use ffmpeg_next::{format::Pixel, util::frame::Video};
        let mut encoder = crate::VideoEncoder::new(&crate::VideoEncodeTarget {
            codec_name: "libx264".into(),
            width: 64,
            height: 64,
            format: Pixel::YUV420P,
            time_base: multiview_core::time::Rational::new(1, 25),
            bit_rate: 100_000,
            gop: 25,
            cuda_device: None,
            color: None,
        })
        .expect("actual native libx264 encoder opens");
        let mut frame = Video::new(Pixel::YUV420P, 64, 64);
        frame.set_pts(Some(0));
        for plane in 0..3 {
            frame
                .data_mut(plane)
                .fill(if plane == 0 { 16 } else { 128 });
        }
        encoder.send_frame(&frame).expect("encode actual frame");
        encoder.send_eof().expect("flush actual encoder");
        let mut found = false;
        while let Some(packet) = encoder.receive_packet().expect("actual encoded packet") {
            if let Some(payload) = packet.data() {
                if let Some(config) = AvcDecoderConfig::from_initial_rap(payload) {
                    assert_eq!(
                        AvcDecoderConfig::from_extradata(&config.description),
                        Some(config)
                    );
                    found = true;
                }
            }
        }
        assert!(found, "actual encoder must emit complete SPS/PPS and IDR");
    }
    fn real_hevc_rap() -> Vec<u8> {
        include_bytes!("../test-fixtures/codec-metadata/libx265-64x64-idr.h265").to_vec()
    }
    #[test]
    fn real_libx265_annex_b_to_hvcc_roundtrip() {
        let bytes = real_hevc_rap();
        let config =
            HevcDecoderConfig::from_initial_rap(&bytes).expect("actual VPS/SPS/PPS and IDR");
        // Main profile, Main compatible (flags 1 and 2 → reversed 0x6), Main tier,
        // level 1 (30 = 1.0 * 30) as libx265 signals a 64x64 picture.
        assert_eq!(config.codec, "hvc1.1.6.L30.90");
        // Byte-identical to FFmpeg's own `hvcC` for these bytes (its mp4
        // muxer, `-tag:v hvc1`), parameter-set arrays included.
        let ffmpeg = "0101600000009000000000001ef000fcfdf8f800000f03a00001001840010c01ffff01600000030090000003000003001eba0240a10001002842010101600000030090000003000003001ea020810596e92930bc05a02000000300200000030321a2000100064401c0718112";
        let ours = config.description.iter().fold(String::new(), |mut hex, b| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
            hex
        });
        assert_eq!(ours, ffmpeg);
        assert_eq!(config.description[0], 1);
        assert_eq!(config.description[1], 0x01);
        assert_eq!(
            config.description[21], 0x0f,
            "lengthSizeMinusOne = 3, one layer, nested"
        );
        assert_eq!(config.description[22], 3);
        assert_eq!(
            HevcDecoderConfig::from_extradata(&config.description),
            Some(config.clone())
        );
        for length in 0..config.description.len() {
            assert!(HevcDecoderConfig::from_extradata(&config.description[..length]).is_none());
        }
        // Samples are always framed with four-byte lengths: a record declaring
        // 1-, 2- or 3-byte lengths is not the canonical one and is refused.
        for size_minus_one in 0..3_u8 {
            let mut other = config.description.clone();
            other[21] = (other[21] & !3) | size_minus_one;
            assert!(HevcDecoderConfig::from_extradata(&other).is_none());
        }
    }
    #[test]
    fn hevc_without_an_idr_or_with_mixed_syntax_fails_closed() {
        let bytes = real_hevc_rap();
        let nals = annex_b_nals(&bytes).expect("NAL units");
        let mut sets = Vec::new();
        for nal in nals
            .iter()
            .filter(|nal| (32..=34).contains(&((nal[0] >> 1) & 63)))
        {
            sets.extend_from_slice(&[0, 0, 0, 1]);
            sets.extend_from_slice(nal);
        }
        assert!(HevcDecoderConfig::from_initial_rap(&sets).is_none());
        assert!(HevcDecoderConfig::from_extradata(&sets).is_some());
        // A CRA (type 21) is not a closed-GOP random-access point.
        let mut cra = bytes.clone();
        cra.extend_from_slice(&[0, 0, 1, 21 << 1, 1, 0xaf]);
        assert!(HevcDecoderConfig::from_initial_rap(&cra).is_none());
        let mut duplicate = bytes.clone();
        duplicate.extend_from_slice(&sets);
        assert!(HevcDecoderConfig::from_initial_rap(&duplicate).is_none());
        // AVC bytes are never read as HEVC.
        assert!(HevcDecoderConfig::from_initial_rap(&real_rap()).is_none());
        assert!(AvcDecoderConfig::from_initial_rap(&bytes).is_none());
    }
    #[test]
    fn hvcc_arrays_must_hold_the_nal_type_they_declare() {
        let config = HevcDecoderConfig::from_initial_rap(&real_hevc_rap()).expect("config");
        // Array headers sit at fixed offsets: 23, then 23 + 5 + len per array.
        let mut starts = Vec::new();
        let mut offset = 23;
        for _ in 0..3 {
            starts.push(offset);
            let len = usize::from(u16::from_be_bytes([
                config.description[offset + 3],
                config.description[offset + 4],
            ]));
            offset += 5 + len;
        }
        assert_eq!(offset, config.description.len());
        // Rewrite one NAL header type inside each array to another set type:
        // the array type no longer matches the NAL it carries.
        for (index, &start) in starts.iter().enumerate() {
            for wrong in [32_u8, 33, 34, 1, 19] {
                if wrong == 32 + u8::try_from(index).expect("index") {
                    continue;
                }
                let mut record = config.description.clone();
                let header = start + 5;
                record[header] = (record[header] & 0x81) | (wrong << 1);
                assert!(
                    HevcDecoderConfig::from_extradata(&record).is_none(),
                    "array {index} carrying NAL type {wrong} must be refused"
                );
            }
            // A corrupt NAL header (forbidden_zero_bit, nuh_layer_id) is refused.
            for mask in [0x80_u8, 0x01] {
                let mut record = config.description.clone();
                record[start + 5] |= mask;
                assert!(HevcDecoderConfig::from_extradata(&record).is_none());
            }
        }
        // VPS and PPS swapped between their arrays (each array type unchanged).
        let nals: Vec<&[u8]> = starts
            .iter()
            .map(|&start| {
                let len = usize::from(u16::from_be_bytes([
                    config.description[start + 3],
                    config.description[start + 4],
                ]));
                &config.description[start + 5..start + 5 + len]
            })
            .collect();
        assert!(HevcDecoderConfig::from_sets(nals[2], nals[1], nals[0]).is_none());
        assert!(HevcDecoderConfig::from_sets(nals[0], nals[1], nals[0]).is_none());
        assert!(HevcDecoderConfig::from_sets(nals[0], nals[1], nals[2]).is_some());
    }
    #[test]
    fn hevc_codec_strings_follow_iso_14496_15() {
        let main10 = HevcSps {
            width: 64,
            height: 64,
            profile_byte: 0x22, // Main tier? no: tier bit 0x20 = High, profile 2
            compatibility: 0x2000_0000,
            constraints: [0xb0, 0, 0, 0, 0, 0],
            level: 153,
            max_sub_layers: 1,
            temporal_id_nested: true,
            chroma_format: 1,
            luma_depth: 2,
            chroma_depth: 2,
        };
        assert_eq!(hevc_codec_string(&main10), "hvc1.2.4.H153.B0");
        let main = HevcSps {
            profile_byte: 0x01,
            compatibility: 0x6000_0000,
            constraints: [0x90, 0, 0, 0, 0, 0],
            level: 123,
            ..main10
        };
        assert_eq!(hevc_codec_string(&main), "hvc1.1.6.L123.90");
    }
    #[test]
    fn real_libx264_annex_b_to_avcc_roundtrip() {
        let bytes = real_rap();
        let before = bytes.clone();
        let config = AvcDecoderConfig::from_initial_rap(&bytes).expect("actual SPS/PPS and IDR");
        assert!(config.codec.starts_with("avc1."));
        assert_eq!(
            AvcDecoderConfig::from_extradata(&config.description),
            Some(config.clone())
        );
        assert_eq!(bytes, before, "metadata does not mutate encoding");
        assert_eq!(
            config.codec,
            format!(
                "avc1.{:02X}{:02X}{:02X}",
                config.description[1], config.description[2], config.description[3]
            )
        );
        for length in 0..config.description.len() {
            assert!(AvcDecoderConfig::from_extradata(&config.description[..length]).is_none());
        }
    }
    #[test]
    fn malformed_mixed_and_truncated_parameter_sets_fail_closed() {
        let bytes = real_rap();
        let nals = annex_b_nals(&bytes).expect("NAL units");
        let mut sets = Vec::new();
        for nal in nals.iter().filter(|nal| matches!(nal[0] & 31, 7 | 8)) {
            sets.extend_from_slice(&[0, 0, 0, 1]);
            sets.extend_from_slice(nal);
        }
        assert!(AvcDecoderConfig::from_initial_rap(&sets).is_none());
        for length in 0..sets.len() {
            assert!(AvcDecoderConfig::from_extradata(&sets[..length]).is_none());
        }
        let mut mixed = bytes.clone();
        mixed.extend_from_slice(&[0, 0, 1, 0x41, 0xff]);
        assert!(AvcDecoderConfig::from_initial_rap(&mixed).is_none());
        let mut duplicate = bytes.clone();
        duplicate.extend_from_slice(&sets);
        assert!(AvcDecoderConfig::from_initial_rap(&duplicate).is_none());
        for bad in [
            &[0, 0, 1, 0x67][..],
            &[0, 0, 1, 0x40, 1][..],
            &[1, 2, 3][..],
        ] {
            assert!(AvcDecoderConfig::from_extradata(bad).is_none());
        }
    }
}
