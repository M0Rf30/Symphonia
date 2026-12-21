// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use core::str;
use std::fmt;
use std::num::NonZero;
use std::sync::Arc;

use log::debug;
use symphonia_core::audio::{Channels, layouts};
use symphonia_core::codecs::audio::AudioCodecId;
use symphonia_core::codecs::audio::well_known::{
    CODEC_ID_ADPCM_G722, CODEC_ID_ADPCM_G726LE, CODEC_ID_ADPCM_IMA_QT, CODEC_ID_ADPCM_IMA_WS,
    CODEC_ID_GSM, CODEC_ID_MACE3, CODEC_ID_MACE6, CODEC_ID_PCM_ALAW, CODEC_ID_PCM_F32BE,
    CODEC_ID_PCM_F64BE, CODEC_ID_PCM_MULAW, CODEC_ID_PCM_S8, CODEC_ID_PCM_S16BE,
    CODEC_ID_PCM_S16LE, CODEC_ID_PCM_S24BE, CODEC_ID_PCM_S24LE, CODEC_ID_PCM_S32BE,
    CODEC_ID_PCM_S32LE, CODEC_ID_PCM_U8,
};
use symphonia_core::errors::{Result, decode_error, unsupported_error};
use symphonia_core::io::ReadBytes;
use symphonia_core::meta::{StandardTag, Tag};
use symphonia_core::util::text;

use crate::common::{
    ChunkParser, FormatALaw, FormatAdpcm, FormatData, FormatIeeeFloat, FormatMuLaw, FormatPcm,
    Id3Chunk, PacketInfo, ParseChunk, ParseChunkTag,
};

use extended::Extended;

/// `CommonChunk` is a required AIFF chunk, containing metadata.
pub struct CommonChunk {
    /// The number of channels.
    pub num_channels: u16,
    /// The number of audio frames.
    pub num_sample_frames: u32,
    /// The sample size in bits.
    pub sample_size: u16,
    /// The sample rate in Hz.
    pub sample_rate: NonZero<u32>,
    /// Extra data associated with the format block conditional upon the format tag.
    pub format_data: FormatData,
}

impl CommonChunk {
    fn read_pcm_fmt(valid_bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        // Sample sizes that are not a multiple of 8 bits are rounded-up to the nearest byte. The
        // data is left justified. Therefore, these cases are essentially equivalent to if the
        // samples were stored with a sample size that was a multiple of 8 bits to begin with.
        let (codec, bits_per_sample) = match valid_bits_per_sample {
            1..=8 => (CODEC_ID_PCM_S8, 8),
            9..=16 => (CODEC_ID_PCM_S16BE, 16),
            17..=24 => (CODEC_ID_PCM_S24BE, 24),
            25..=32 => (CODEC_ID_PCM_S32BE, 32),
            _ => return decode_error("aiff: bits per sample for pcm must be between 1-32 bits"),
        };

        let channels = map_aiff_channel_count(num_channels)?;
        Ok(FormatData::Pcm(FormatPcm { bits_per_sample, valid_bits_per_sample, channels, codec }))
    }

    fn read_alaw_pcm_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        if bits_per_sample != 16 {
            debug!("bits per sample not 16 for alaw");
        }
        let channels = map_aiff_channel_count(num_channels)?;
        Ok(FormatData::ALaw(FormatALaw { codec: CODEC_ID_PCM_ALAW, channels }))
    }

    fn read_mulaw_pcm_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        if bits_per_sample != 16 {
            debug!("bits per sample not 16 for u-law");
        }
        let channels = map_aiff_channel_count(num_channels)?;
        Ok(FormatData::MuLaw(FormatMuLaw { codec: CODEC_ID_PCM_MULAW, channels }))
    }

    /// Build a PCM format whose coded and valid sample widths are equal.
    fn make_pcm_fmt(
        bits_per_sample: u16,
        num_channels: u16,
        codec: AudioCodecId,
    ) -> Result<FormatData> {
        let channels = map_aiff_channel_count(num_channels)?;
        Ok(FormatData::Pcm(FormatPcm {
            bits_per_sample,
            valid_bits_per_sample: bits_per_sample,
            channels,
            codec,
        }))
    }

    fn read_in24_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        if bits_per_sample != 24 {
            return decode_error("aifc: bits per sample invalid for in14");
        }
        Self::make_pcm_fmt(bits_per_sample, num_channels, CODEC_ID_PCM_S24BE)
    }

    fn read_in32_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        if bits_per_sample != 32 {
            return decode_error("aifc: bits per sample invalid for in32");
        }
        Self::make_pcm_fmt(bits_per_sample, num_channels, CODEC_ID_PCM_S32BE)
    }

    fn read_23ni_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        if bits_per_sample != 32 {
            return decode_error("aifc: bits per sample invalid for 23ni");
        }
        Self::make_pcm_fmt(bits_per_sample, num_channels, CODEC_ID_PCM_S32LE)
    }

    fn read_fl32_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        if bits_per_sample != 32 {
            debug!("bits per sample is not 32 for fl32 format");
        }

        let channels = map_aiff_channel_count(num_channels)?;
        Ok(FormatData::IeeeFloat(FormatIeeeFloat { channels, codec: CODEC_ID_PCM_F32BE }))
    }

    fn read_fl64_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        if bits_per_sample != 64 {
            debug!("bits per sample is not 64 for fl64 format");
        }

        let channels = map_aiff_channel_count(num_channels)?;
        Ok(FormatData::IeeeFloat(FormatIeeeFloat { channels, codec: CODEC_ID_PCM_F64BE }))
    }

    /// Apple QuickTime IMA 4:1 ADPCM (`ima4`). Each channel is coded as an independent 34-byte
    /// block of 64 samples. The blocks of all channels are stored one after the other.
    fn read_ima4_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        if bits_per_sample != 16 {
            debug!("bits per sample is not 16 for ima4 format");
        }
        let channels = map_aiff_channel_count(num_channels)?;
        let Some(block_align) = 34u16.checked_mul(num_channels)
        else {
            return decode_error("aiff: too many channels for ima4");
        };
        Ok(FormatData::Adpcm(FormatAdpcm {
            block_align,
            bits_per_sample: 4,
            channels,
            codec: CODEC_ID_ADPCM_IMA_QT,
            extra_data: None,
        }))
    }

    /// The AIFF-C codecs that FFmpeg's `ff_codec_aiff_tags` maps and whose frames need no extra
    /// parameters: ITU-T G.722 (`G722`), G.726 (`G726`, always 5 bits per sample, little-endian
    /// bit packing) and Westwood IMA ADPCM (`ADP4`). FFmpeg's `aiff_read_header` uses a block
    /// align of 1 byte per channel for all of them.
    fn read_headerless_adpcm_fmt(codec: AudioCodecId, num_channels: u16) -> Result<FormatData> {
        let channels = map_aiff_channel_count(num_channels)?;
        let bits_per_sample = match codec {
            CODEC_ID_ADPCM_G726LE => 5,
            CODEC_ID_ADPCM_G722 => 8,
            _ => 4,
        };
        Ok(FormatData::Adpcm(FormatAdpcm {
            block_align: num_channels,
            bits_per_sample,
            channels,
            codec,
            extra_data: None,
        }))
    }

    /// GSM 06.10 full-rate (`GSM `): mono, 33-byte blocks of one 160-sample frame, as FFmpeg's
    /// `aiff_read_header` sets up.
    fn read_gsm_fmt(num_channels: u16) -> Result<FormatData> {
        if num_channels != 1 {
            return unsupported_error("aiff: gsm supports only 1 channel");
        }
        let channels = map_aiff_channel_count(num_channels)?;
        Ok(FormatData::Adpcm(FormatAdpcm {
            block_align: 33,
            bits_per_sample: 0,
            channels,
            codec: CODEC_ID_GSM,
            extra_data: None,
        }))
    }

    /// Apple MACE 3:1 (`MAC3`) and 6:1 (`MAC6`). A block of 6 frames is 2 (MACE 3:1) or 1 (MACE
    /// 6:1) bytes per channel, with the channels interleaved byte-wise.
    fn read_mace_fmt(codec: AudioCodecId, num_channels: u16) -> Result<FormatData> {
        let channels = map_aiff_channel_count(num_channels)?;
        if num_channels > 2 {
            return unsupported_error("aiff: mace supports at most 2 channels");
        }
        let bytes_per_channel = if codec == CODEC_ID_MACE3 { 2 } else { 1 };
        Ok(FormatData::Adpcm(FormatAdpcm {
            block_align: bytes_per_channel * num_channels,
            bits_per_sample: 8,
            channels,
            codec,
            extra_data: None,
        }))
    }

    fn read_sowt_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        // 'sowt' is the little-endian counterpart of 'twos'. QuickTime also uses it for 8, 24, and
        // 32-bit integer PCM.
        let codec = match bits_per_sample {
            8 => CODEC_ID_PCM_S8,
            16 => CODEC_ID_PCM_S16LE,
            24 => CODEC_ID_PCM_S24LE,
            32 => CODEC_ID_PCM_S32LE,
            _ => return decode_error("aiff: bits per sample for sowt must be 8, 16, 24 or 32"),
        };

        Self::make_pcm_fmt(bits_per_sample, num_channels, codec)
    }

    fn read_twos_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        let codec = match bits_per_sample {
            8 => CODEC_ID_PCM_S8,
            16 => CODEC_ID_PCM_S16BE,
            24 => CODEC_ID_PCM_S24BE,
            32 => CODEC_ID_PCM_S32BE,
            _ => return decode_error("aiff: bits per sample for twos must be 8, 16, 24 or 32"),
        };

        Self::make_pcm_fmt(bits_per_sample, num_channels, codec)
    }

    fn read_raw_fmt(bits_per_sample: u16, num_channels: u16) -> Result<FormatData> {
        let codec = match bits_per_sample {
            8 => CODEC_ID_PCM_U8,
            _ => return decode_error("aiff: bits per sample for raw must be 8 bits"),
        };

        Self::make_pcm_fmt(bits_per_sample, num_channels, codec)
    }

    pub fn packet_info(&self) -> Result<PacketInfo> {
        match &self.format_data {
            FormatData::Pcm(pcm) => pcm.make_packet_info(),
            FormatData::ALaw(alaw) => alaw.make_packet_info(),
            FormatData::MuLaw(mulaw) => mulaw.make_packet_info(),
            FormatData::IeeeFloat(ieee) => ieee.make_packet_info(),
            FormatData::Extensible(ext) => ext.make_packet_info(),
            FormatData::Adpcm(adpcm) => adpcm.make_packet_info(),
            FormatData::Mpeg(mpeg) => mpeg.make_packet_info(),
            FormatData::Es(es) => es.make_packet_info(),
        }
    }
}

impl ParseChunk for CommonChunk {
    fn parse<B: ReadBytes>(reader: &mut B, _tag: [u8; 4], _: u32) -> Result<CommonChunk> {
        let num_channels = reader.read_be_u16()?;
        let num_sample_frames = reader.read_be_u32()?;
        let sample_size = reader.read_be_u16()?;
        let sample_rate = read_sample_rate(reader)?;
        let format_data = Self::read_pcm_fmt(sample_size, num_channels)?;

        Ok(CommonChunk { num_channels, num_sample_frames, sample_size, sample_rate, format_data })
    }
}

impl fmt::Display for CommonChunk {
    //TODO: perhaps place this in riff.rs to share with wave etc
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "CommonChunk {{")?;
        writeln!(f, "\tnum_channels: {},", self.num_channels)?;
        writeln!(f, "\tsample_rate: {} Hz,", self.sample_rate)?;
        writeln!(f, "\tsample_size: {},", self.sample_size)?;

        match self.format_data {
            FormatData::Pcm(ref pcm) => {
                writeln!(f, "\tformat_data: Pcm {{")?;
                writeln!(f, "\t\tbits_per_sample: {},", pcm.bits_per_sample)?;
                writeln!(f, "\t\tvalid_bits_per_sample: {},", pcm.valid_bits_per_sample)?;
                writeln!(f, "\t\tchannels: {},", pcm.channels)?;
                writeln!(f, "\t\tcodec: {},", pcm.codec)?;
            }
            FormatData::ALaw(ref alaw) => {
                writeln!(f, "\tformat_data: MuLaw {{")?;
                writeln!(f, "\t\tchannels: {},", alaw.channels)?;
                writeln!(f, "\t\tcodec: {},", alaw.codec)?;
            }
            FormatData::MuLaw(ref mulaw) => {
                writeln!(f, "\tformat_data: MuLaw {{")?;
                writeln!(f, "\t\tchannels: {},", mulaw.channels)?;
                writeln!(f, "\t\tcodec: {},", mulaw.codec)?;
            }
            FormatData::IeeeFloat(ref ieee) => {
                writeln!(f, "\tformat_data: IeeeFloat {{")?;
                writeln!(f, "\t\tchannels: {},", ieee.channels)?;
                writeln!(f, "\t\tcodec: {},", ieee.codec)?;
            }
            FormatData::Extensible(_) => {
                writeln!(f, "\tformat_data: Extensible DISPLAY UNSUPPORTED {{")?;
            }
            FormatData::Adpcm(ref adpcm) => {
                writeln!(f, "\tformat_data: Adpcm {{")?;
                writeln!(f, "\t\tblock_align: {},", adpcm.block_align)?;
                writeln!(f, "\t\tchannels: {},", adpcm.channels)?;
                writeln!(f, "\t\tcodec: {},", adpcm.codec)?;
            }
            FormatData::Mpeg(_) => {
                writeln!(f, "\tformat_data: Mpeg DISPLAY UNSUPPORTED {{")?;
            }
            FormatData::Es(_) => {
                writeln!(f, "\tformat_data: Es DISPLAY UNSUPPORTED {{")?;
            }
        };

        writeln!(f, "\t}}")?;
        writeln!(f, "}}")
    }
}

pub trait CommonChunkParser {
    fn parse_aiff<B: ReadBytes>(self, reader: &mut B) -> Result<CommonChunk>;
    fn parse_aifc<B: ReadBytes>(self, reader: &mut B) -> Result<CommonChunk>;
}

impl CommonChunkParser for ChunkParser<CommonChunk> {
    fn parse_aiff<B: ReadBytes>(self, reader: &mut B) -> Result<CommonChunk> {
        self.parse(reader)
    }

    fn parse_aifc<B: ReadBytes>(self, reader: &mut B) -> Result<CommonChunk> {
        let chunk_start = reader.pos();
        let num_channels = reader.read_be_u16()?;
        let num_sample_frames = reader.read_be_u32()?;
        let sample_size = reader.read_be_u16()?;
        let sample_rate = read_sample_rate(reader)?;
        let compression_type = reader.read_quad_bytes()?;

        // Ignore the compression_name pascal string.
        ignore_pascal_string(reader)?;

        // AIFC producers may append private data to COMM. Consume any remaining bytes here before
        // the next chunk header is read (pdeljanov/Symphonia#575).
        let consumed = reader.pos().saturating_sub(chunk_start);
        if consumed > u64::from(self.len) {
            return decode_error("aifc: malformed COMM chunk");
        }
        reader.ignore_bytes(u64::from(self.len) - consumed)?;

        let format_data = match &compression_type {
            b"none" | b"NONE" => CommonChunk::read_pcm_fmt(sample_size, num_channels),
            b"alaw" | b"ALAW" => CommonChunk::read_alaw_pcm_fmt(sample_size, num_channels),
            b"ulaw" | b"ULAW" => CommonChunk::read_mulaw_pcm_fmt(sample_size, num_channels),
            b"in24" | b"IN24" => CommonChunk::read_in24_fmt(sample_size, num_channels),
            b"in32" | b"IN32" => CommonChunk::read_in32_fmt(sample_size, num_channels),
            b"23ni" | b"23NI" => CommonChunk::read_23ni_fmt(sample_size, num_channels),
            b"fl32" | b"FL32" => CommonChunk::read_fl32_fmt(sample_size, num_channels),
            b"fl64" | b"FL64" => CommonChunk::read_fl64_fmt(sample_size, num_channels),
            b"sowt" | b"SOWT" => CommonChunk::read_sowt_fmt(sample_size, num_channels),
            b"twos" | b"TWOS" => CommonChunk::read_twos_fmt(sample_size, num_channels),
            b"ima4" | b"IMA4" => CommonChunk::read_ima4_fmt(sample_size, num_channels),
            b"G722" => CommonChunk::read_headerless_adpcm_fmt(CODEC_ID_ADPCM_G722, num_channels),
            b"G726" => CommonChunk::read_headerless_adpcm_fmt(CODEC_ID_ADPCM_G726LE, num_channels),
            b"ADP4" => CommonChunk::read_headerless_adpcm_fmt(CODEC_ID_ADPCM_IMA_WS, num_channels),
            b"GSM " => CommonChunk::read_gsm_fmt(num_channels),
            b"MAC3" => CommonChunk::read_mace_fmt(CODEC_ID_MACE3, num_channels),
            b"MAC6" => CommonChunk::read_mace_fmt(CODEC_ID_MACE6, num_channels),
            b"raw " | b"RAW " => CommonChunk::read_raw_fmt(sample_size, num_channels),
            _ => return unsupported_error("aifc: compression type not supported"),
        }?;

        Ok(CommonChunk { num_channels, num_sample_frames, sample_size, sample_rate, format_data })
    }
}

/// `SoundChunk` is a required AIFF chunk, containing the audio data.
pub struct SoundChunk {
    pub len: Option<u32>,
    #[allow(dead_code)]
    pub offset: u32,
    #[allow(dead_code)]
    pub block_size: u32,
    pub data_start_pos: u64,
}

impl SoundChunk {
    /// Create an empty sound chunk starting at the specified data start position.
    pub fn empty(data_start_pos: u64) -> Self {
        SoundChunk { len: Some(0), offset: 0, block_size: 0, data_start_pos }
    }
}

impl ParseChunk for SoundChunk {
    fn parse<B: ReadBytes>(reader: &mut B, _: [u8; 4], len: u32) -> Result<SoundChunk> {
        // Validate minimum size. A length of 0 is the exception: ffmpeg leaves it unset when
        // encoding aiff to a pipe, where the data extends to the end of the stream.
        if len != 0 && len < 8 {
            return decode_error("aiff: invalid chunk size for sound chunk");
        }

        let offset = reader.read_be_u32()?;
        let block_size = reader.read_be_u32()?;

        // A non-zero block size only states that the sound data is aligned to blocks of that size
        // (with `offset` bytes of leading padding to achieve it). It does not change how the
        // sample frames are laid out, so it can be ignored when reading.

        // An unknown length (0, or u32::MAX as in the wave reader) has no bound to check the
        // offset against.
        let data_len = if len == 0 || len == u32::MAX {
            None
        }
        else {
            if offset > len - 8 {
                return decode_error("aiff: sound data offset too large");
            }

            Some(len - offset - 8)
        };

        reader.ignore_bytes(u64::from(offset))?;

        let data_start_pos = reader.pos();

        Ok(SoundChunk { len: data_len, offset, block_size, data_start_pos })
    }
}

pub struct MarkerChunk {
    pub markers: Vec<Marker>,
}

pub struct Marker {
    pub id: i16,
    pub ts: u32,
    pub name: String,
}

impl ParseChunk for MarkerChunk {
    fn parse<B: ReadBytes>(reader: &mut B, _tag: [u8; 4], _len: u32) -> Result<Self> {
        let num_markers = reader.read_be_u16()?;

        let mut markers = Vec::with_capacity(usize::from(num_markers));

        for _ in 0..num_markers {
            let id = reader.read_be_i16()?;
            let ts = reader.read_be_u32()?;
            let name = read_pascal_string(reader)?;

            markers.push(Marker { id, ts, name });
        }

        Ok(MarkerChunk { markers })
    }
}

pub struct AppSpecificChunk {
    pub application: String,
    pub data: Box<[u8]>,
}

impl ParseChunk for AppSpecificChunk {
    fn parse<B: ReadBytes>(reader: &mut B, _tag: [u8; 4], len: u32) -> Result<Self> {
        let start_pos = reader.pos();

        // The application signature.
        let signature = reader.read_quad_bytes()?;

        // If the signature is "pdos", an application name is present before the app-specific data.
        let application = match &signature {
            b"pdos" => read_pascal_string(reader)?,
            _ => format!("{:x}", u32::from_be_bytes(signature)),
        };

        // The remainder of the chunk is the app-specific data.
        let consumed = (reader.pos() - start_pos) as u32;

        if consumed > len {
            return decode_error("aiff: malformed application-specific chunk");
        }

        let data = reader.read_boxed_slice_exact((len - consumed) as usize)?;

        Ok(AppSpecificChunk { application, data })
    }
}

/// A chunk without a defined meaning to the reader (`INST`, `MIDI`, `AESD`, `SAXL`) that is
/// preserved verbatim.
pub struct RawChunk {
    pub ident: String,
    pub data: Box<[u8]>,
}

impl ParseChunk for RawChunk {
    fn parse<B: ReadBytes>(reader: &mut B, tag: [u8; 4], len: u32) -> Result<Self> {
        let data = reader.read_boxed_slice_exact(len as usize)?;
        Ok(RawChunk { ident: String::from_utf8_lossy(&tag).into_owned(), data })
    }
}

pub struct CommentsChunk {
    pub comments: Vec<Comment>,
}

pub struct Comment {
    /// Comment creation timestamp.
    #[allow(dead_code)]
    pub timestamp: u32,
    pub marker_id: i16,
    pub text: String,
}

impl ParseChunk for CommentsChunk {
    fn parse<B: ReadBytes>(reader: &mut B, _tag: [u8; 4], _len: u32) -> Result<Self> {
        let num_comments = reader.read_be_u16()?;

        let mut comments = Vec::with_capacity(usize::from(num_comments));

        for _ in 0..num_comments {
            let timestamp = reader.read_be_u32()?;
            let marker_id = reader.read_be_i16()?;
            let len = reader.read_be_u16()?;
            let buf = reader.read_boxed_slice_exact(usize::from(len))?;

            // The comment text is padded with a zero byte to an even length. The pad byte is not
            // included in the count.
            if len & 1 == 1 {
                reader.read_byte()?;
            }

            comments.push(Comment { timestamp, marker_id, text: decode_string(&buf) });
        }

        Ok(CommentsChunk { comments })
    }
}

pub struct TextChunk {
    pub tag: Tag,
}

impl ParseChunk for TextChunk {
    fn parse<B: ReadBytes>(reader: &mut B, tag: [u8; 4], len: u32) -> Result<Self> {
        let text = reader.read_boxed_slice_exact(len as usize)?;

        let value = Arc::new(decode_string(&text));

        let std_tag = match &tag {
            b"NAME" => StandardTag::TrackTitle(value.clone()),
            // The author chunk is the artist of the work.
            b"AUTH" => StandardTag::Artist(value.clone()),
            b"(c) " => StandardTag::Copyright(value.clone()),
            b"ANNO" => StandardTag::Comment(value.clone()),
            _ => return decode_error("aiff: unknown text chunk"),
        };

        let tag_key = match str::from_utf8(&tag) {
            Ok(s) => s,
            Err(_) => return decode_error("aiff: tag key is not valid UTF-8"),
        };
        let tag = Tag::new_from_parts(tag_key, value, Some(std_tag));

        Ok(TextChunk { tag })
    }
}

pub enum RiffAiffChunks {
    Common(ChunkParser<CommonChunk>),
    Sound(ChunkParser<SoundChunk>),
    Marker(ChunkParser<MarkerChunk>),
    AppSpecific(ChunkParser<AppSpecificChunk>),
    Comments(ChunkParser<CommentsChunk>),
    Raw(ChunkParser<RawChunk>),
    Text(ChunkParser<TextChunk>),
    Id3(ChunkParser<Id3Chunk>),
}

macro_rules! parser {
    ($class:expr, $result:ty, $tag:expr, $len:expr) => {
        Some($class(ChunkParser::<$result>::new($tag, $len)))
    };
}

impl ParseChunkTag for RiffAiffChunks {
    fn parse_tag(tag: [u8; 4], len: u32) -> Option<Self> {
        match &tag {
            b"COMM" => parser!(RiffAiffChunks::Common, CommonChunk, tag, len),
            b"SSND" => parser!(RiffAiffChunks::Sound, SoundChunk, tag, len),
            b"MARK" => parser!(RiffAiffChunks::Marker, MarkerChunk, tag, len),
            b"APPL" => parser!(RiffAiffChunks::AppSpecific, AppSpecificChunk, tag, len),
            b"COMT" => parser!(RiffAiffChunks::Comments, CommentsChunk, tag, len),
            b"INST" | b"MIDI" | b"AESD" | b"SAXL" => {
                parser!(RiffAiffChunks::Raw, RawChunk, tag, len)
            }
            b"NAME" | b"AUTH" | b"(c) " | b"ANNO" => {
                parser!(RiffAiffChunks::Text, TextChunk, tag, len)
            }
            b"ID3 " | b"id3 " => parser!(RiffAiffChunks::Id3, Id3Chunk, tag, len),
            _ => None,
        }
    }
}

fn read_sample_rate<B: ReadBytes>(reader: &mut B) -> Result<NonZero<u32>> {
    let mut buf: [u8; 10] = [0; 10];
    reader.read_buf_exact(&mut buf)?;

    let sample_rate_f64 = Extended::from_be_bytes(buf).to_f64();

    // Do not allow infinite or NaN sample rates.
    if sample_rate_f64.is_infinite() || sample_rate_f64.is_nan() {
        return decode_error("aiff: sample rate is not a real number");
    }

    // Round to the nearest integer like FFmpeg: the rate of 22 kHz MACE files is 22254.5454 Hz.
    // Do not allow a 0 Hz sample rates.
    let sample_rate = match NonZero::new(sample_rate_f64.round() as u32) {
        Some(sample_rate) => sample_rate,
        _ => return decode_error("aiff: sample rate cannot be 0"),
    };

    Ok(sample_rate)
}

fn ignore_pascal_string<B: ReadBytes>(reader: &mut B) -> Result<()> {
    let mut len = u64::from(reader.read_byte()?);
    if len & 1 == 0 {
        len += 1;
    }
    Ok(reader.ignore_bytes(len)?)
}

fn read_pascal_string<B: ReadBytes>(reader: &mut B) -> Result<String> {
    let len = reader.read_byte()?;
    let value = reader.read_boxed_slice_exact(usize::from(len))?;

    // If the length of the string data is even, then the total length of the pascal string would be
    // odd with the length byte. Read an additional padding byte such that the pascal string is an
    // even length in total.
    if len & 1 == 0 {
        let _ = reader.read_byte()?;
    }

    Ok(decode_string(&value))
}

fn decode_string(data: &[u8]) -> String {
    // Stop at a null-terminator. Control character usage is undefined in AIFF, so preserve them.
    let data = data.split(|&b| b == 0).next().unwrap_or_default();

    // The AIFF specification defines text as ASCII, but modern taggers (e.g., ffmpeg) write UTF-8.
    // Latin-1 text is not valid UTF-8 in practice, so try UTF-8 first and only fall back to Latin-1
    // if the text is not valid UTF-8.
    match str::from_utf8(data) {
        Ok(text) => text.to_string(),
        Err(_) => text::decode_iso8859_1_lossy(data).collect(),
    }
}

fn map_aiff_channel_count(count: u16) -> Result<Channels> {
    let channels = match count {
        0 => return decode_error("aiff: invalid channel count"),
        1 => layouts::CHANNEL_LAYOUT_MONO,
        2 => layouts::CHANNEL_LAYOUT_STEREO,
        3 => layouts::CHANNEL_LAYOUT_3P0,
        // Channel layouts consisting of more than 3 channels are poorly defined, or have
        // conflicting definitions. Treat these cases as discrete channels.
        _ => Channels::Discrete(count),
    };
    Ok(channels)
}

#[cfg(test)]
mod tests {
    use symphonia_core::io::BufReader;

    use super::*;

    #[test]
    fn text_is_decoded_as_utf8_with_latin1_fallback() {
        // UTF-8, as written by modern taggers.
        assert_eq!(
            decode_string("T\u{e9}st T\u{ed}tle \u{65e5}\u{672c}".as_bytes()),
            "T\u{e9}st T\u{ed}tle \u{65e5}\u{672c}"
        );
        // Not valid UTF-8, so Latin-1.
        assert_eq!(decode_string(b"T\xe9st"), "T\u{e9}st");
        // Terminated at the first NUL.
        assert_eq!(decode_string(b"abc\0def"), "abc");
        assert_eq!(decode_string(b""), "");
    }

    #[test]
    fn text_chunks_map_to_standard_tags() {
        let cases: [([u8; 4], &[u8]); 4] = [
            (*b"NAME", "T\u{e9}st".as_bytes()),
            (*b"AUTH", b"An Artist"),
            (*b"(c) ", b"(c) 2016"),
            (*b"ANNO", b"A comment"),
        ];

        for (tag, text) in cases {
            let mut reader = BufReader::new(text);
            let chunk = TextChunk::parse(&mut reader, tag, text.len() as u32).unwrap();

            let value = str::from_utf8(text).unwrap();

            match (&tag, chunk.tag.std.as_ref().unwrap()) {
                (b"NAME", StandardTag::TrackTitle(v))
                | (b"AUTH", StandardTag::Artist(v))
                | (b"(c) ", StandardTag::Copyright(v))
                | (b"ANNO", StandardTag::Comment(v)) => assert_eq!(v.as_str(), value),
                (tag, std) => panic!("unexpected standard tag for {tag:?}: {std:?}"),
            }
        }
    }
}
