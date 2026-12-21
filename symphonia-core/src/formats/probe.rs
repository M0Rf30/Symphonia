// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The `probe` module provides methods and traits to support auto-detection of media formats from
//! arbitrary media streams.

use std::io::{Seek, SeekFrom};

use crate::common::Tier;
use crate::errors::{Error, Result, unsupported_error};
use crate::formats::{FormatInfo, FormatOptions, FormatReader};
use crate::io::{MediaSource, MediaSourceStream, ReadBytes, ScopedStream, SeekBuffered};
use crate::meta::{MetadataInfo, MetadataOptions, MetadataReader, MetadataSideData};

use log::{debug, error, trace, warn};

mod bloom {

    fn fnv1a32(value: &[u8; 2]) -> u32 {
        const INIT: u32 = 0x811c_9dc5;
        const PRIME: u32 = 0x0100_0193;

        let mut state = INIT;

        for byte in value.iter() {
            state = (state ^ u32::from(*byte)).wrapping_mul(PRIME);
        }

        state
    }

    pub struct BloomFilter {
        filter: Box<[u64]>,
    }

    impl Default for BloomFilter {
        fn default() -> Self {
            BloomFilter { filter: vec![0; BloomFilter::M >> 6].into_boxed_slice() }
        }
    }

    impl BloomFilter {
        /// The number of bits, m, used by the bloom filter. Use 16384 bits (2KiB) by default.
        const M: usize = 2 * 1024 * 8;

        pub fn insert(&mut self, key: &[u8; 2]) {
            let hash = fnv1a32(key);

            let h0 = (hash >> 16) as u16;
            let h1 = (hash >> 0) as u16;

            let i0 = h0 as usize & (BloomFilter::M - 1);
            let i1 = h0.wrapping_add(h1.wrapping_mul(1)) as usize & (BloomFilter::M - 1);
            let i2 = h0.wrapping_add(h1.wrapping_mul(2)) as usize & (BloomFilter::M - 1);

            self.filter[i0 >> 6] |= 1 << (i0 & 63);
            self.filter[i1 >> 6] |= 1 << (i1 & 63);
            self.filter[i2 >> 6] |= 1 << (i2 & 63);
        }

        pub fn may_contain(&self, key: &[u8; 2]) -> bool {
            let hash = fnv1a32(key);

            let h0 = (hash >> 16) as u16;
            let h1 = (hash >> 0) as u16;

            let i0 = h0 as usize & (BloomFilter::M - 1);
            let i1 = h0.wrapping_add(h1.wrapping_mul(1)) as usize & (BloomFilter::M - 1);
            let i2 = h0.wrapping_add(h1.wrapping_mul(2)) as usize & (BloomFilter::M - 1);

            if (self.filter[i0 >> 6] & (1 << (i0 & 63))) == 0 {
                return false;
            }
            if (self.filter[i1 >> 6] & (1 << (i1 & 63))) == 0 {
                return false;
            }
            if (self.filter[i2 >> 6] & (1 << (i2 & 63))) == 0 {
                return false;
            }

            true
        }
    }
}

/// Anchors are explicit fixed offsets from the end of a media stream that should be searched for
/// format markers.
#[derive(Copy, Clone)]
pub enum Anchors {
    /// No anchors.
    None,
    /// Exclusive anchors indicate that the format markers will only searched for at the anchor
    /// points.
    Exclusive(&'static [u32]),
    /// Supplemental anchors indicate that the format markers will first be scanned for at the
    /// anchor points, then from the beginning of the stream.
    Supplemental(&'static [u32]),
    /// Trailing scan readers have no markers, and are not anchored to fixed offsets. Instead, the
    /// probe instantiates the reader once while probing for trailing metadata, after all fixed
    /// anchors have been probed, and the reader is itself responsible for locating (by seeking
    /// relative to the end of the stream) and reading its metadata. The position of the stream when
    /// the reader is instantiated is unspecified. A reader that does not find metadata should
    /// return an error from `read_all`.
    ///
    /// This is intended for metadata that is appended to a stream but can't be found from a
    /// fixed offset, such as an ID3v2 tag without a footer.
    TrailingScan,
}

/// The probe match specification provides declarative information that is used by a `Probe` to
/// detect the presence of a specific container or metadata format while scanning a
/// `MediaSourceStream`.
#[derive(Copy, Clone)]
pub struct ProbeDataMatchSpec {
    /// A list of case-insensitive file extensions that are generally used by the format.
    pub extensions: &'static [&'static str],
    /// A list of case-insensitive MIME types that are generally used by the format.
    pub mime_types: &'static [&'static str],
    /// A byte-string start-of-format marker that will be searched for within the stream. Typically
    /// some magic numbers associated with start of the container or metadata format.
    pub markers: &'static [&'static [u8]],
}

/// Container format-specific probe data.
#[derive(Copy, Clone)]
pub struct ProbeFormatData {
    /// The match specification used by the probe to match against the media source stream.
    pub spec: ProbeDataMatchSpec,
    /// A description of the container format and reader if a match with the basic probe data is
    /// found.
    pub info: FormatInfo,
}

/// Metadata format-specific probe data.
#[derive(Copy, Clone)]
pub struct ProbeMetadataData {
    /// The match specification used by the probe to match against the media source stream.
    pub spec: ProbeDataMatchSpec,
    /// A description of the metadata format and reader if a match with the basic probe data is
    /// found.
    pub info: MetadataInfo,
    /// Anchors to search.
    pub anchors: Anchors,
}

/// `FormatReader` probe factory function. Creates a boxed `FormatReader`.
pub type FormatFactoryFn =
    for<'s> fn(MediaSourceStream<'s>, FormatOptions) -> Result<Box<dyn FormatReader + 's>>;

/// `MetadataReader` probe factory function. Creates a boxed `MetadataReader`.
pub type MetadataFactoryFn =
    for<'s> fn(MediaSourceStream<'s>, MetadataOptions) -> Result<Box<dyn MetadataReader + 's>>;

/// A probe match is the result of one probe iteration on a given media source stream.
///
/// A probe match provides a basic description of the matching container or metadata format, and a
/// factory function to instantiate a reader for it.
#[derive(Copy, Clone)]
enum ProbeMatch {
    Format {
        /// A basic description about the container format.
        info: FormatInfo,
        /// A factory function to create an instance of the matching format reader.
        factory: FormatFactoryFn,
    },
    Metadata {
        /// A basic description about the metadata format.
        info: MetadataInfo,
        /// A factory function to create an instance of the matching metadata reader.
        factory: MetadataFactoryFn,
    },
}

/// A function pointer to the score function of the registered probeable.
type ScoreFn = fn(ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score>;

/// Private/internal generalized representation of a probeable format or metadata reader.
#[derive(Copy, Clone)]
struct GenericProbeMatch {
    /// The match specification.
    spec: ProbeDataMatchSpec,
    /// A function to assign a likelihood score that the media source, readable with scoped access
    /// via. the provided stream, is the start of a metadate or container format
    score: ScoreFn,
    /// Format or metadata reader specific match information.
    specific: ProbeMatch,
    /// Anchors.
    anchors: Anchors,
}

impl GenericProbeMatch {
    /// Returns `true` if this match should be tested based on the probe type.
    fn should_test(&self, is_trailing_probe: bool) -> bool {
        match self.anchors {
            // Matches with no anchors should only be tested on non-trailing probes.
            Anchors::None => !is_trailing_probe,
            // Matches with exclusive anchors should only be tested on trailing probes.
            Anchors::Exclusive(_) => is_trailing_probe,
            // Matches with supplemental anchors should always be tested.
            Anchors::Supplemental(_) => true,
            // Matches with a trailing scan have no markers, and are instantiated explicitly.
            Anchors::TrailingScan => false,
        }
    }
}

/// A short-lived, read-only view of a format or metadata reader registered with a [`Probe`].
///
/// Returned by [`Probe::formats`].
#[derive(Copy, Clone)]
pub struct RegisteredFormat<'a> {
    spec: &'a ProbeDataMatchSpec,
    specific: &'a ProbeMatch,
    tier: Tier,
}

/// Basic information about a registered reader, common to both format and metadata readers.
#[derive(Copy, Clone)]
pub enum RegisteredFormatInfo<'a> {
    /// The reader is a container `FormatReader`.
    Format(&'a FormatInfo),
    /// The reader is a `MetadataReader`.
    Metadata(&'a MetadataInfo),
}

impl<'a> RegisteredFormat<'a> {
    /// Returns basic information describing the registered reader.
    pub fn info(&self) -> RegisteredFormatInfo<'a> {
        match self.specific {
            ProbeMatch::Format { info, .. } => RegisteredFormatInfo::Format(info),
            ProbeMatch::Metadata { info, .. } => RegisteredFormatInfo::Metadata(info),
        }
    }

    /// Returns `true` if this registration is for a container `FormatReader`.
    pub fn is_format(&self) -> bool {
        matches!(self.specific, ProbeMatch::Format { .. })
    }

    /// Returns the case-insensitive file extensions generally used by this format.
    pub fn extensions(&self) -> &'static [&'static str] {
        self.spec.extensions
    }

    /// Returns the case-insensitive MIME types generally used by this format.
    pub fn mime_types(&self) -> &'static [&'static str] {
        self.spec.mime_types
    }

    /// Returns the registration tier (preferred, standard, or fallback) this reader was
    /// registered at.
    pub fn tier(&self) -> Tier {
        self.tier
    }
}

/// The result of a scoring operation.
pub enum Score {
    /// The format is not supported.
    Unsupported,
    /// The format is supported with a confidence between 0 (not confident) and 255 (very
    /// confident).
    Supported(u8),
}

/// The `Scoreable` trait defines the scoring functionality a reader must implement to support
/// probing for a container or metadata format.
pub trait Scoreable {
    /// Using scoped access to a `MediaSourceStream`, calculate and return a value between 0 and 255
    /// indicating the confidence of the reader in decoding or parsing the stream.
    ///
    /// If the format is definitely not supported, then score should return [`Score::Unsupported`]
    /// since a score of 0 is still considered supported, even if unlikely.
    ///
    /// If an error is returned, errors other than [`Error::IoError`] (excluding the unexpected EOF
    /// kind) are treated as if [`Score::Unsupported`] was returned. All other IO errors abort
    /// the probe operation.
    fn score(src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score>;
}

/// To support probing, a `FormatReader` must implement the `ProbeableFormat` trait.
pub trait ProbeableFormat<'s>: FormatReader + Scoreable {
    /// Create an instance of the format reader.
    fn try_probe_new(
        mss: MediaSourceStream<'s>,
        opts: FormatOptions,
    ) -> Result<Box<dyn FormatReader + 's>>
    where
        Self: Sized;

    /// Returns a list of probe data that a [`Probe`] will use to determine if the reader
    /// implementing this trait may support the media source stream.
    fn probe_data() -> &'static [ProbeFormatData];
}

/// To support probing, a `MetadataReader` must implement the `ProbeableMetadata` trait.
pub trait ProbeableMetadata<'s>: MetadataReader + Scoreable {
    /// Create an instance of the metadata reader.
    fn try_probe_new(
        mss: MediaSourceStream<'s>,
        opts: MetadataOptions,
    ) -> Result<Box<dyn MetadataReader + 's>>
    where
        Self: Sized;

    /// Returns a list of probe data that a [`Probe`] will use to determine if the reader
    /// implementing this trait may support the media source stream.
    fn probe_data() -> &'static [ProbeMetadataData];
}

/// A `Hint` provides additional information and context when probing a media source stream.
///
/// For example, the `Probe` cannot examine the extension or mime-type of the media because
/// `MediaSourceStream` abstracts away such details. However, the embedder may have this information
/// from a file path, HTTP header, email attachment metadata, etc. `Hint`s are optional, and won't
/// lead the probe astray if they're wrong. A hint never excludes a reader, but when several
/// readers in the same tier score equally for a stream, readers whose registered extensions or
/// MIME types match the hint are preferred.
#[derive(Clone, Debug, Default)]
pub struct Hint {
    extension: Option<String>,
    mime_type: Option<String>,
}

impl Hint {
    /// Instantiate an empty `Hint`.
    pub fn new() -> Self {
        Hint { extension: None, mime_type: None }
    }

    /// Add a file extension hint.
    pub fn with_extension(&mut self, extension: &str) -> &mut Self {
        self.extension = Some(extension.to_owned());
        self
    }

    /// Add a MIME/Media-type hint.
    pub fn mime_type(&mut self, mime_type: &str) -> &mut Self {
        self.mime_type = Some(mime_type.to_owned());
        self
    }

    /// Returns `true` if the hinted extension or MIME type is one of those in `spec`.
    ///
    /// Extensions are compared case-insensitively, ignoring a leading dot. MIME types are compared
    /// case-insensitively, ignoring any parameters (e.g., `; charset=utf-8`).
    fn matches(&self, spec: &ProbeDataMatchSpec) -> bool {
        let ext_match = self.extension.as_deref().is_some_and(|ext| {
            let ext = ext.strip_prefix('.').unwrap_or(ext);
            spec.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))
        });

        ext_match
            || self.mime_type.as_deref().is_some_and(|mime| {
                let mime = mime.split(';').next().unwrap_or(mime).trim();
                spec.mime_types.iter().any(|m| m.eq_ignore_ascii_case(mime))
            })
    }
}

/// Options for controlling the behaviour of a `Probe`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ProbeOptions {
    /// The maximum number of bytes that will be scanned from the media source before giving up.
    ///
    /// The default is 1 MB, the maximum is 4 GB.
    pub max_probe_depth: u32,
    /// The maximum number of bytes a score operation may read before it will be forced to abort.
    ///
    /// The larger this value is, the larger the media source buffer must be, and therefore the more
    /// memory is consumed.
    ///
    /// The default is 16 kB, the maximum is 64 kB.
    pub max_score_depth: u16,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            max_probe_depth: 1 * 1024 * 1024, // 1 MB
            max_score_depth: 16 * 1024,       // 16 kB
        }
    }
}

/// `Probe` scans a `MediaSourceStream` for metadata and container formats, and provides an
/// iterator-like interface to instantiate readers for the formats encountered.
#[derive(Default)]
pub struct Probe {
    filter: bloom::BloomFilter,
    preferred: Vec<GenericProbeMatch>,
    standard: Vec<GenericProbeMatch>,
    fallback: Vec<GenericProbeMatch>,
    anchors: Vec<u32>,
    /// Every marker a forward (non-trailing) scan can match, sorted. Checked against the bytes at
    /// a bloom filter hit before running the per-tier reader search, which is far more expensive.
    /// Without this, a marker prefix common in padding (e.g. MPEG-PS `00 00 01 BA` in runs of
    /// zeros) sends every byte position through the full search.
    forward_markers: Vec<&'static [u8]>,
    /// For each distinct 2-byte prefix of `forward_markers`, sorted: the prefix and the index of
    /// the first marker with it.
    forward_prefixes: Vec<(u16, usize)>,
    /// The most leading zero bytes of any of `forward_markers`, or `None` if a marker is all
    /// zeros. Inside a run of zeros, a marker can then only start this many bytes before the end
    /// of the run, so the rest of the run is skipped without testing each position.
    zero_run_lookback: Option<u32>,
    opts: ProbeOptions,
}

impl Probe {
    /// Instantiate a probe with default options.
    pub fn new() -> Self {
        Probe::new_with_options(&Default::default())
    }

    /// Instantiate a probe with custom options.
    pub fn new_with_options(opts: &ProbeOptions) -> Self {
        Probe { opts: *opts, ..Default::default() }
    }

    /// Register the parameterized format reader at the standard tier.
    pub fn register_format<P>(&mut self)
    where
        for<'a> P: ProbeableFormat<'a>,
    {
        self.register_format_at_tier::<P>(Tier::Standard);
    }

    /// Register the parameterized metadata reader at the standard tier.
    pub fn register_metadata<P>(&mut self)
    where
        for<'a> P: ProbeableMetadata<'a>,
    {
        self.register_metadata_at_tier::<P>(Tier::Standard);
    }

    /// Register the parameterized format reader at a specific tier.
    pub fn register_format_at_tier<P>(&mut self, tier: Tier)
    where
        for<'a> P: ProbeableFormat<'a>,
    {
        for data in P::probe_data() {
            // Build a generic format probe candidate.
            let candidate = GenericProbeMatch {
                spec: data.spec,
                score: P::score,
                specific: ProbeMatch::Format {
                    info: data.info,
                    factory: |mss, opts| P::try_probe_new(mss, opts),
                },
                anchors: Anchors::None,
            };

            self.register(tier, candidate);
        }
    }

    /// Register the parameterized metadata reader at a specific tier.
    pub fn register_metadata_at_tier<P>(&mut self, tier: Tier)
    where
        for<'a> P: ProbeableMetadata<'a>,
    {
        for data in P::probe_data() {
            // Build a generic metadata probe candidate.
            let candidate = GenericProbeMatch {
                spec: data.spec,
                score: P::score,
                specific: ProbeMatch::Metadata {
                    info: data.info,
                    factory: |mss, opts| P::try_probe_new(mss, opts),
                },
                anchors: data.anchors,
            };

            match data.anchors {
                Anchors::Exclusive(anchors) | Anchors::Supplemental(anchors) => {
                    self.anchors.extend_from_slice(anchors);
                    // Iterating a stream backwards is very inefficient because a seek backwards
                    // invalidates the entire lookahead buffer. Therefore, the list of anchors is
                    // sorted from largest to smallest offset so that the iteration can be in the
                    // forward direction.
                    self.anchors.sort_by(|a, b| b.cmp(a));
                    self.anchors.dedup();
                }
                _ => (),
            }

            // Register candidate.
            self.register(tier, candidate);
        }
    }

    fn register(&mut self, tier: Tier, candidate: GenericProbeMatch) {
        // Insert 2-byte prefixes for each marker into the bloom filter.
        for marker in candidate.spec.markers {
            let mut prefix = [0u8; 2];

            match marker.len() {
                2..=16 => prefix.copy_from_slice(&marker[0..2]),
                _ => panic!("invalid marker length (only 2-16 bytes supported)."),
            }

            self.filter.insert(&prefix);
        }

        if candidate.should_test(false) {
            for &marker in candidate.spec.markers {
                // Kept sorted so markers sharing leading bytes are contiguous (see
                // `marker_follows`).
                if let Err(at) = self.forward_markers.binary_search(&marker) {
                    self.forward_markers.insert(at, marker);
                }
            }

            self.forward_prefixes.clear();
            for (i, marker) in self.forward_markers.iter().enumerate() {
                let prefix = u16::from_be_bytes([marker[0], marker[1]]);
                if self.forward_prefixes.last().is_none_or(|e| e.0 != prefix) {
                    self.forward_prefixes.push((prefix, i));
                }
            }

            self.zero_run_lookback = self.forward_markers.iter().try_fold(0, |max, marker| {
                let zeros = marker.iter().take_while(|&&b| b == 0).count();
                (zeros < marker.len()).then(|| max.max(zeros as u32))
            });
        }

        // Register at the desired tier.
        match tier {
            Tier::Preferred => self.preferred.push(candidate),
            Tier::Standard => self.standard.push(candidate),
            Tier::Fallback => self.fallback.push(candidate),
        }
    }

    /// Searches the provided `MediaSourceStream` for a container format. Any metadata that is read
    /// during the search will be queued and attached to the `FormatReader` instance once a
    /// container format is found.
    ///
    /// While scanning for a marker, an unexpected end of input or exhaustion of the search limit
    /// returns [`Error::Unsupported`]. Other errors reading the next byte are returned as
    /// [`Error::IoError`].
    pub fn probe<'s>(
        &self,
        hint: &Hint,
        mut mss: MediaSourceStream<'s>,
        mut fmt_opts: FormatOptions,
        meta_opts: MetadataOptions,
    ) -> Result<Box<dyn FormatReader + 's>> {
        // Probe for trailing metadata only if the media source stream is seekable, and the length
        // is known.
        if mss.is_seekable() {
            if let Some(end) = mss.byte_len() {
                // The initial position of the stream will be restored after probing for trailing
                // metadata.
                let init_pos = mss.pos();

                mss = self.probe_trailing(mss, end, &mut fmt_opts, meta_opts)?;

                // Restore position.
                mss.seek(SeekFrom::Start(init_pos))?;
            }
        }

        // Loop over all elements in the stream until a container format is found.
        loop {
            match self.next(&mut mss, hint)? {
                // If a container format is found, return an instance to it's reader.
                ProbeMatch::Format { factory, .. } => {
                    // Instantiate the format reader.
                    return factory(mss, fmt_opts);
                }
                // If metadata was found, instantiate the metadata reader, read the metadata, and
                // push it onto the metadata log. Metadata that fails to read (typically a marker
                // that is a false match inside junk, padding or picture data) is skipped, and the
                // scan resumes one byte past its marker instead of failing the whole probe.
                ProbeMatch::Metadata { factory, .. } => {
                    let marker_pos = mss.pos();
                    let mut reader = factory(mss, meta_opts)?;
                    let result = read_and_append_metadata(&mut reader, &mut fmt_opts);
                    let short_name = reader.metadata_info().short_name;
                    mss = reader.into_inner();

                    if let Err(err) = result {
                        if let Error::IoError(io) = &err {
                            if io.kind() != std::io::ErrorKind::UnexpectedEof {
                                return Err(err);
                            }
                        }

                        warn!("skipping '{short_name}' metadata at {marker_pos}: {err}");

                        let resume = marker_pos + 1;
                        if mss.seek_buffered(resume) != resume {
                            if !mss.is_seekable() {
                                // The marker is gone from the buffer and cannot be sought back
                                // to; resume from wherever the reader stopped.
                                continue;
                            }
                            mss.seek(SeekFrom::Start(resume))?;
                        }
                    }
                }
            }
        }

        // This function returns when either the end-of-stream is reached, an error occurs, or a
        // container format is found.
    }

    /// Scans for trailing metadata relative to the end position of the provided
    /// `MediaSourceStream`.
    fn probe_trailing<'s>(
        &self,
        mut mss: MediaSourceStream<'s>,
        end: u64,
        fmt_opts: &mut FormatOptions,
        meta_opts: MetadataOptions,
    ) -> Result<MediaSourceStream<'s>> {
        debug_assert!(mss.is_seekable());

        // The position of the media source stream after a reader successfully reads the stream.
        let mut last_reader_end = 0;

        // Probe the anchor points.
        for anchor in self.anchors.iter().copied().map(u64::from) {
            // Skip anchor if the anchor offset exceeds the source length, or intersects the last
            // read precedes the end of the last successful read.
            if anchor > end || end - anchor < last_reader_end {
                debug!("skipping trailing metadata offset -{anchor}");
                continue;
            }

            trace!("probing for trailing metadata at offset -{} ({})", anchor, end - anchor);

            // Seek to the anchor point. In this best case, this seek will only invalidate the
            // lookahead buffer once for the first anchor, and then seek around the lookahead buffer
            // for the remainder.
            let anchor_pos = end - anchor;

            if mss.seek_buffered(anchor_pos) != anchor_pos {
                mss.seek(SeekFrom::Start(anchor_pos))?;
            }

            // There is potentially nothing of interest at this offset. Read a 2-byte window to test
            // with the bloom filter.
            let win = mss.read_double_bytes()?;

            if self.filter.may_contain(&win) {
                // Re-align to the start of the marker.
                mss.seek_buffered_rel(-2);

                if let Some(ProbeMatch::Metadata { factory, .. }) =
                    self.find_best_reader(&mut mss, true, &Hint::new())?
                {
                    let mut reader = factory(mss, meta_opts)?;

                    // When reading anchored metadata fails it is reasonable to just ignore the
                    // error and continue because the MSS will be repositioned immediately after
                    // anyways.
                    let is_ok = read_and_append_metadata(&mut reader, fmt_opts).is_ok();

                    if !is_ok {
                        warn!(
                            "skipping trailing '{}' metadata due to error while reading it",
                            reader.metadata_info().short_name
                        );
                    }

                    mss = reader.into_inner();

                    // If metadata was successfully read, then only anchor positions that are after
                    // the reader's current position need to be checked.
                    if is_ok {
                        last_reader_end = mss.pos();
                    }
                }
            }
        }

        // Run the readers that locate their own metadata at the end of the stream.
        for desc in self.preferred.iter().chain(&self.standard).chain(&self.fallback) {
            let (Anchors::TrailingScan, ProbeMatch::Metadata { info, factory }) =
                (desc.anchors, desc.specific)
            else {
                continue;
            };

            trace!("scanning for trailing '{}' metadata", info.short_name);

            let mut reader = factory(mss, meta_opts)?;

            // Not finding any metadata is the common case, and is not noteworthy.
            if let Err(err) = read_and_append_metadata(&mut reader, fmt_opts) {
                debug!("no trailing '{}' metadata: {}", info.short_name, err);
            }

            mss = reader.into_inner();
        }

        Ok(mss)
    }

    /// Scans the provided `MediaSourceStream` from the current position for the best next metadata
    /// or format reader. If a match is found, returns it.
    fn next(&self, mss: &mut MediaSourceStream<'_>, hint: &Hint) -> Result<ProbeMatch> {
        let mut win = 0u16;

        let init_pos = mss.pos();
        let mut count = 0;

        // Scan the stream byte-by-byte. Shifting each byte through a 2-byte window. A read error
        // other than the end of the stream is returned to the caller rather than reported as an
        // unsupported format (pdeljanov/Symphonia#637).
        loop {
            let byte = match mss.read_byte() {
                Ok(byte) => byte,
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(Error::IoError(err)),
            };

            win = (win << 8) | u16::from(byte);

            count += 1;

            if count > self.opts.max_probe_depth {
                break;
            }

            // Zero padding is common between metadata and audio. Skip the inside of a run of zeros
            // in a tight loop, then step back so that every position a marker could still start at
            // is tested.
            if win == 0 {
                if let Some(lookback) = self.zero_run_lookback {
                    let mut run = 0;
                    while count + run < self.opts.max_probe_depth {
                        match mss.read_byte() {
                            Ok(0) => run += 1,
                            Ok(_) => {
                                mss.seek_buffered_rel(-1);
                                break;
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
                            Err(err) => return Err(Error::IoError(err)),
                        }
                    }
                    let back = run.min(lookback);
                    mss.seek_buffered_rel(-(back as isize));
                    count += run - back;
                }
            }

            if count % 4096 == 0 {
                debug!(
                    "searching for format marker... {}+{} / {} bytes",
                    init_pos, count, self.opts.max_probe_depth
                );
            }

            // Use the bloom filter to check if the the 2-byte window may be a prefix of a
            // registered marker, then whether a registered marker follows in full. Only then run
            // the reader search.
            if self.filter.may_contain(&win.to_be_bytes())
                && self.marker_follows(mss, win.to_be_bytes())?
            {
                // Re-align the stream to the start of the marker.
                mss.seek_buffered_rel(-2);

                // Try to find the best matching format or metadata.
                if let Some(probed) = self.find_best_reader(mss, false, hint)? {
                    warn_junk_bytes(mss.pos(), init_pos);
                    return Ok(probed);
                }

                // If no match was found, re-align the stream to the end of the 2-byte window, and
                // continue probing.
                mss.seek_buffered_rel(2);
            }
        }

        if count < self.opts.max_probe_depth {
            error!("probe reached EOF at {count} bytes");
        }
        else {
            // Could not find any marker within the probe limit.
            error!("reached probe limit of {} bytes", self.opts.max_probe_depth);
        }

        unsupported_error("core (probe): no suitable format reader found")
    }

    /// Returns `true` if the 2-byte `prefix` that was just read starts a forward-scan marker that
    /// matches in full. The stream position is unchanged.
    ///
    /// This runs at every bloom filter hit, which is every byte of a zero run (due to the MPEG-PS
    /// start code), so it must be cheap: the sorted markers are narrowed one byte at a time, and
    /// most hits are rejected after reading a single byte.
    fn marker_follows(&self, mss: &mut MediaSourceStream<'_>, prefix: [u8; 2]) -> Result<bool> {
        // Markers sharing their first `n` bytes are contiguous in the sorted list, and a marker of
        // length `n` sorts first among them.
        let narrow = |live: &[&'static [u8]], n: usize, byte: u8| {
            let lo = live.partition_point(|m| m[n] < byte);
            let hi = live.partition_point(|m| m[n] <= byte);
            (lo, hi)
        };

        let Ok(i) =
            self.forward_prefixes.binary_search_by_key(&u16::from_be_bytes(prefix), |e| e.0)
        else {
            // A bloom filter false positive, or a prefix of trailing-only markers.
            return Ok(false);
        };
        let lo = self.forward_prefixes[i].1;
        let hi = self.forward_prefixes.get(i + 1).map_or(self.forward_markers.len(), |e| e.1);
        let mut live = &self.forward_markers[lo..hi];

        let mut n = 2;
        let found = loop {
            match live.first() {
                None => break false,
                Some(m) if m.len() == n => break true,
                Some(_) => (),
            }

            let byte = match mss.read_byte() {
                Ok(byte) => byte,
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break false,
                Err(err) => return Err(Error::IoError(err)),
            };

            let (lo, hi) = narrow(live, n, byte);
            live = &live[lo..hi];
            n += 1;
        };

        mss.seek_buffered_rel(-((n - 2) as isize));
        Ok(found)
    }

    /// Find the best reader.
    ///
    /// The first tier (preferred, then standard, then fallback) containing a supported reader
    /// wins. Within that tier, the reader with the highest score is selected. Ties are resolved
    /// in favour of readers whose extensions or MIME types match the `hint`, and then in favour of
    /// the reader registered first.
    fn find_best_reader(
        &self,
        mss: &mut MediaSourceStream<'_>,
        is_trailing: bool,
        hint: &Hint,
    ) -> Result<Option<ProbeMatch>> {
        // Read upto a 16 byte window starting with the marker.
        let mut win = [0u8; 16];
        let win_len = mss.read_buf(&mut win)?;

        // Re-align the stream to the start of the marker for scoring.
        mss.seek_buffered_rel(-(win_len as isize));

        // Only the bytes actually read are candidates for a marker match.
        let win = &win[..win_len];

        // Try to find a descriptor in the preferred tier.
        if let Some(inst) =
            find_reader(mss, &self.preferred, win, self.opts.max_score_depth, is_trailing, hint)?
        {
            return Ok(Some(inst));
        }

        // Try to find a descriptor in the standard tier.
        if let Some(inst) =
            find_reader(mss, &self.standard, win, self.opts.max_score_depth, is_trailing, hint)?
        {
            return Ok(Some(inst));
        }

        // Try to find a descriptor in the fallback tier.
        if let Some(inst) =
            find_reader(mss, &self.fallback, win, self.opts.max_score_depth, is_trailing, hint)?
        {
            return Ok(Some(inst));
        }

        Ok(None)
    }

    /// Returns an allocation-free iterator over every format and metadata reader registered with
    /// this `Probe`, across all registration tiers.
    ///
    /// The same reader may appear more than once if it was registered with multiple probe data
    /// entries (e.g., separate entries for different marker sets), or if it was registered at
    /// more than one tier. Callers that need a de-duplicated list should key on
    /// [`RegisteredFormat::info`]'s `short_name`.
    pub fn formats(&self) -> impl Iterator<Item = RegisteredFormat<'_>> {
        self.preferred
            .iter()
            .map(|m| (Tier::Preferred, m))
            .chain(self.standard.iter().map(|m| (Tier::Standard, m)))
            .chain(self.fallback.iter().map(|m| (Tier::Fallback, m)))
            .map(|(tier, m)| RegisteredFormat { spec: &m.spec, specific: &m.specific, tier })
    }
}

fn read_and_append_metadata<'s>(
    reader: &mut Box<dyn MetadataReader + 's>,
    fmt_opts: &mut FormatOptions,
) -> Result<()> {
    // Read all metadata and get a metadata revision.
    let metadata = reader.read_all()?;

    debug!("appending '{}' metadata", reader.metadata_info().short_name);

    // Append it to the metadata log.
    fmt_opts.external_data.metadata.get_or_insert_with(Default::default).push(metadata.revision);

    // Append relevant side data.
    for side_data in metadata.side_data {
        match side_data {
            MetadataSideData::Chapters(chapters) => {
                debug!("appending '{}' chapters", reader.metadata_info().short_name);

                fmt_opts.external_data.chapters = Some(chapters)
            }
        }
    }

    // Consume the metadata reader and return the media source stream to the caller.
    Ok(())
}

fn find_reader(
    mss: &mut MediaSourceStream<'_>,
    descs: &[GenericProbeMatch],
    win: &[u8],
    max_depth: u16,
    is_trailing: bool,
    hint: &Hint,
) -> Result<Option<ProbeMatch>> {
    // Ensure the seekback buffer can satisfy the maximum amount of bytes a score operation may
    // consume.
    mss.ensure_seekback_buffer(usize::from(max_depth));

    // The highest score seen so far. Only a strictly higher score replaces it, so ties go to the
    // candidate scored first: hinted candidates (first pass), then registration order.
    let mut best: Option<(u8, ProbeMatch)> = None;

    // Score candidates matching the hint first, then the rest.
    let candidates = [true, false].into_iter().flat_map(|hinted| {
        descs.iter().filter(move |d| d.should_test(is_trailing) && hint.matches(&d.spec) == hinted)
    });

    for desc in candidates {
        // If any format descriptor marker matches, then the format should be scored.
        let should_score = desc.spec.markers.iter().any(|marker| {
            // A marker longer than the bytes read (end of stream) cannot match.
            let is_match = win.starts_with(marker);

            if is_match {
                trace!("found the marker {:x?} @ {} bytes", marker, mss.pos());
            }

            is_match
        });

        // If a match is found, then score using the descriptor's score function.
        if should_score {
            if let Score::Supported(score) = score(desc, mss, max_depth)? {
                match &desc.specific {
                    ProbeMatch::Format { info, .. } => {
                        debug!("format reader '{}' scored {}", info.short_name, score)
                    }
                    ProbeMatch::Metadata { info, .. } => {
                        debug!("metadata reader '{}' scored {}", info.short_name, score)
                    }
                }

                if best.is_none_or(|(best_score, _)| score > best_score) {
                    best = Some((score, desc.specific));
                }

                // No later candidate can beat the maximum score.
                if score == u8::MAX {
                    break;
                }

                continue;
            }

            match &desc.specific {
                ProbeMatch::Format { info, .. } => {
                    trace!("format reader '{}' failed scoring", info.short_name)
                }
                ProbeMatch::Metadata { info, .. } => {
                    trace!("metadata reader '{}' failed scoring", info.short_name)
                }
            }
        }
    }

    if let Some((score, specific)) = best {
        match &specific {
            ProbeMatch::Format { info, .. } => {
                debug!("selected format reader '{}' with score {}", info.short_name, score)
            }
            ProbeMatch::Metadata { info, .. } => {
                debug!("selected metadata reader '{}' with score {}", info.short_name, score)
            }
        }
    }

    Ok(best.map(|(_, specific)| specific))
}

fn score(
    candidate: &GenericProbeMatch,
    mss: &mut MediaSourceStream<'_>,
    max_depth: u16,
) -> Result<Score> {
    // Save the initial position to rewind back to after scoring is complete.
    let init_pos = mss.pos();

    // Perform the scoring operation.
    let result = match (candidate.score)(ScopedStream::new(mss, u64::from(max_depth))) {
        Err(Error::IoError(err)) if err.kind() != std::io::ErrorKind::UnexpectedEof => {
            // IO errors that are not an unexpected end-of-file (or out-of-bounds) error, abort the
            // entire probe operation.
            Err(Error::IoError(err))
        }
        Err(err) => {
            // All other errors are caught and return unsupported.
            trace!("score function failed: {err}");
            Ok(Score::Unsupported)
        }
        result => result,
    };

    // Rewind to the initial position.
    mss.seek_buffered(init_pos);

    result
}

fn warn_junk_bytes(pos: u64, init_pos: u64) {
    // Warn if junk bytes were skipped.
    if pos > init_pos {
        warn!("skipped {} bytes of junk at {}", pos - init_pos, init_pos);
    }
}

/// Convenience macro for declaring a `ProbeData` for a `FormatReader`.
#[macro_export]
macro_rules! support_format {
    ($info:expr, $exts:expr, $mimes:expr, $markers:expr) => {
        symphonia_core::formats::probe::ProbeFormatData {
            spec: symphonia_core::formats::probe::ProbeDataMatchSpec {
                extensions: $exts,
                mime_types: $mimes,
                markers: $markers,
            },
            info: $info,
        }
    };
}

/// Convenience macro for declaring a `ProbeData` for a `MetadataReader`.
#[macro_export]
macro_rules! support_metadata {
    ($info:expr, $exts:expr, $mimes:expr, $markers:expr) => {
        symphonia_core::formats::probe::ProbeMetadataData {
            spec: symphonia_core::formats::probe::ProbeDataMatchSpec {
                extensions: $exts,
                mime_types: $mimes,
                markers: $markers,
            },
            info: $info,
            anchors: symphonia_core::formats::probe::Anchors::None,
        }
    };
    ($info:expr, $exts:expr, $mimes:expr, $markers:expr, $anchors:expr) => {
        symphonia_core::formats::probe::ProbeMetadataData {
            spec: symphonia_core::formats::probe::ProbeDataMatchSpec {
                extensions: $exts,
                mime_types: $mimes,
                markers: $markers,
            },
            info: $info,
            anchors: $anchors,
        }
    };
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::formats::{FormatId, Metadata, Packet, SeekMode, SeekTo, SeekedTo, Track};
    use crate::meta::MetadataLog;

    struct DummyFormatReader;

    impl Scoreable for DummyFormatReader {
        fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
            Ok(Score::Supported(255))
        }
    }

    const DUMMY_FORMAT_INFO: FormatInfo =
        FormatInfo { format: FormatId(0x1234), short_name: "dummy", long_name: "Dummy Format" };

    impl<'s> ProbeableFormat<'s> for DummyFormatReader {
        fn try_probe_new(
            _mss: MediaSourceStream<'s>,
            _opts: FormatOptions,
        ) -> Result<Box<dyn FormatReader + 's>> {
            unimplemented!("not exercised by the enumeration test")
        }

        fn probe_data() -> &'static [ProbeFormatData] {
            &[ProbeFormatData {
                spec: ProbeDataMatchSpec {
                    extensions: &["dmy"],
                    mime_types: &["application/x-dummy"],
                    markers: &[b"DMY1"],
                },
                info: DUMMY_FORMAT_INFO,
            }]
        }
    }

    impl FormatReader for DummyFormatReader {
        fn format_info(&self) -> &FormatInfo {
            &DUMMY_FORMAT_INFO
        }

        fn media_info(&self) -> &crate::formats::MediaInfo {
            unimplemented!()
        }

        fn metadata(&mut self) -> Metadata<'_> {
            unimplemented!()
        }

        fn seek(&mut self, _mode: SeekMode, _to: SeekTo) -> Result<SeekedTo> {
            unimplemented!()
        }

        fn tracks(&self) -> &[Track] {
            &[]
        }

        fn next_packet(&mut self) -> Result<Option<Packet>> {
            unimplemented!()
        }

        fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
        where
            Self: 's,
        {
            unimplemented!()
        }
    }

    #[test]
    fn formats_enumerates_registered_readers() {
        let mut probe = Probe::default();
        probe.register_format::<DummyFormatReader>();

        let found: Vec<_> = probe.formats().collect();
        assert_eq!(found.len(), 1);

        let reg = &found[0];
        assert!(reg.is_format());
        assert_eq!(reg.extensions(), &["dmy"]);
        assert_eq!(reg.mime_types(), &["application/x-dummy"]);
        assert!(matches!(reg.tier(), Tier::Standard));

        match reg.info() {
            RegisteredFormatInfo::Format(info) => assert_eq!(info.short_name, "dummy"),
            RegisteredFormatInfo::Metadata(_) => panic!("expected a format registration"),
        }
    }

    /// A format whose marker ends in zero bytes, which is what zero padding past the end of the
    /// stream looks like to a marker comparison.
    struct ZeroTailFormatReader;

    impl Scoreable for ZeroTailFormatReader {
        fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
            Ok(Score::Supported(255))
        }
    }

    impl<'s> ProbeableFormat<'s> for ZeroTailFormatReader {
        fn try_probe_new(
            _mss: MediaSourceStream<'s>,
            _opts: FormatOptions,
        ) -> Result<Box<dyn FormatReader + 's>> {
            unimplemented!("not exercised by the marker test")
        }

        fn probe_data() -> &'static [ProbeFormatData] {
            &[ProbeFormatData {
                spec: ProbeDataMatchSpec {
                    extensions: &[],
                    mime_types: &[],
                    markers: &[b"AB\0\0"],
                },
                info: FormatInfo { format: FormatId(0x4321), short_name: "zt", long_name: "ZT" },
            }]
        }
    }

    impl FormatReader for ZeroTailFormatReader {
        fn format_info(&self) -> &FormatInfo {
            unimplemented!()
        }

        fn media_info(&self) -> &crate::formats::MediaInfo {
            unimplemented!()
        }

        fn metadata(&mut self) -> Metadata<'_> {
            unimplemented!()
        }

        fn seek(&mut self, _mode: SeekMode, _to: SeekTo) -> Result<SeekedTo> {
            unimplemented!()
        }

        fn tracks(&self) -> &[Track] {
            &[]
        }

        fn next_packet(&mut self) -> Result<Option<Packet>> {
            unimplemented!()
        }

        fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
        where
            Self: 's,
        {
            unimplemented!()
        }
    }

    fn best_reader_short_name(bytes: &'static [u8]) -> Option<&'static str> {
        let mut probe = Probe::default();
        probe.register_format::<ZeroTailFormatReader>();

        let source = std::io::Cursor::new(bytes);
        let mut mss = MediaSourceStream::new(Box::new(source), Default::default());

        match probe.find_best_reader(&mut mss, false, &Hint::new()).unwrap() {
            Some(ProbeMatch::Format { info, .. }) => Some(info.short_name),
            Some(ProbeMatch::Metadata { .. }) => panic!("unexpected metadata match"),
            None => None,
        }
    }

    #[test]
    fn find_best_reader_matches_full_marker() {
        assert_eq!(best_reader_short_name(b"AB\0\0rest of the stream"), Some("zt"));
        assert_eq!(best_reader_short_name(b"AB\0\0"), Some("zt"));
    }

    #[test]
    fn find_best_reader_does_not_match_marker_past_end_of_stream() {
        // The stream ends inside the marker. The unread tail of the window must not be mistaken
        // for the marker's zero bytes.
        assert_eq!(best_reader_short_name(b"AB"), None);
        assert_eq!(best_reader_short_name(b"AB\0"), None);
    }

    fn candidate(
        name: &'static str,
        exts: &'static [&'static str],
        mimes: &'static [&'static str],
        score: ScoreFn,
    ) -> GenericProbeMatch {
        GenericProbeMatch {
            spec: ProbeDataMatchSpec { extensions: exts, mime_types: mimes, markers: &[b"SC"] },
            score,
            specific: ProbeMatch::Format {
                info: FormatInfo { format: FormatId(0x5555), short_name: name, long_name: name },
                factory: |_, _| crate::errors::unsupported_error("not instantiated"),
            },
            anchors: Anchors::None,
        }
    }

    fn pick(probe: &Probe, hint: &Hint) -> Option<&'static str> {
        let source = std::io::Cursor::new(b"SC rest of the stream");
        let mut mss = MediaSourceStream::new(Box::new(source), Default::default());

        match probe.find_best_reader(&mut mss, false, hint).unwrap() {
            Some(ProbeMatch::Format { info, .. }) => Some(info.short_name),
            Some(ProbeMatch::Metadata { .. }) => panic!("unexpected metadata match"),
            None => None,
        }
    }

    fn score_100(_: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Supported(100))
    }

    fn score_200(_: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Supported(200))
    }

    fn score_none(_: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Unsupported)
    }

    #[test]
    fn best_score_in_tier_wins_over_registration_order() {
        let mut probe = Probe::default();
        probe.register(Tier::Standard, candidate("low", &[], &[], score_100));
        probe.register(Tier::Standard, candidate("unsupported", &[], &[], score_none));
        probe.register(Tier::Standard, candidate("high", &[], &[], score_200));

        assert_eq!(pick(&probe, &Hint::new()), Some("high"));
    }

    #[test]
    fn equal_scores_resolve_to_first_registered() {
        let mut probe = Probe::default();
        probe.register(Tier::Standard, candidate("a", &["a"], &[], score_100));
        probe.register(Tier::Standard, candidate("b", &["b"], &[], score_100));

        assert_eq!(pick(&probe, &Hint::new()), Some("a"));
    }

    #[test]
    fn a_higher_tier_wins_regardless_of_score() {
        let mut probe = Probe::default();
        probe.register(Tier::Fallback, candidate("fallback", &[], &[], score_200));
        probe.register(Tier::Standard, candidate("standard", &[], &[], score_100));

        assert_eq!(pick(&probe, &Hint::new()), Some("standard"));
    }

    #[test]
    fn hint_breaks_score_ties_but_does_not_override_scores() {
        let mut probe = Probe::default();
        probe.register(Tier::Standard, candidate("a", &["aa"], &["audio/a"], score_100));
        probe.register(Tier::Standard, candidate("b", &["bb"], &["audio/b"], score_100));
        probe.register(Tier::Standard, candidate("c", &["cc"], &[], score_200));

        let mut hint = Hint::new();
        hint.with_extension(".BB");
        assert_eq!(pick(&probe, &hint), Some("c"));

        let mut probe = Probe::default();
        probe.register(Tier::Standard, candidate("a", &["aa"], &["audio/a"], score_100));
        probe.register(Tier::Standard, candidate("b", &["bb"], &["audio/b"], score_100));

        assert_eq!(pick(&probe, &hint), Some("b"));

        let mut hint = Hint::new();
        hint.mime_type("Audio/B; codecs=x");
        assert_eq!(pick(&probe, &hint), Some("b"));

        let mut hint = Hint::new();
        hint.with_extension("zz");
        assert_eq!(pick(&probe, &hint), Some("a"));
    }

    // Silence unused-import warnings for items only referenced through the dummy impl.
    #[allow(dead_code)]
    struct FailingSource {
        data: &'static [u8],
        pos: usize,
    }

    impl std::io::Read for FailingSource {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "source failure",
                ));
            }
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    fn probe_failing(
        data: &'static [u8],
        probe: &Probe,
    ) -> Result<Box<dyn FormatReader + 'static>> {
        let source = crate::io::ReadOnlySource::new(FailingSource { data, pos: 0 });
        probe.probe(
            &Hint::new(),
            MediaSourceStream::new(Box::new(source), Default::default()),
            FormatOptions::default(),
            MetadataOptions::default(),
        )
    }

    #[test]
    fn probe_returns_source_error() {
        // The scan loop.
        match probe_failing(b"", &Probe::new()) {
            Err(Error::IoError(err)) => {
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
                assert_eq!(err.to_string(), "source failure");
            }
            _ => panic!("expected source I/O error"),
        }

        // While matching the rest of a marker whose prefix was found.
        let mut probe = Probe::new();
        probe.register_format::<DummyFormatReader>();
        assert!(matches!(probe_failing(b"DMY", &probe), Err(Error::IoError(_))));
    }

    #[test]
    fn probe_returns_unsupported_at_eof_and_depth_limit() {
        let mut probe = Probe::new();
        probe.register_format::<DummyFormatReader>();

        let eof = probe.probe(
            &Hint::new(),
            MediaSourceStream::new(Box::new(std::io::Cursor::new(vec![1, 2])), Default::default()),
            FormatOptions::default(),
            MetadataOptions::default(),
        );
        assert!(matches!(eof, Err(Error::Unsupported(_))));

        let opts = ProbeOptions { max_probe_depth: 2, ..Default::default() };
        let mut probe = Probe::new_with_options(&opts);
        probe.register_format::<DummyFormatReader>();
        let limit = probe.probe(
            &Hint::new(),
            MediaSourceStream::new(
                Box::new(std::io::Cursor::new(b"xxxxDMY1".to_vec())),
                Default::default(),
            ),
            FormatOptions::default(),
            MetadataOptions::default(),
        );
        assert!(matches!(limit, Err(Error::Unsupported(_))));
    }

    fn _assert_metadata_log_type(_: &MetadataLog) {}
}
