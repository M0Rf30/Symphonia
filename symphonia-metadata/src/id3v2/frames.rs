// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! ID3v2 frame readers.

use std::collections::HashMap;
use std::str;

use symphonia_core::errors::{Result, decode_error};
use symphonia_core::io::{BufReader, ReadBytes};
use symphonia_core::meta::RawTagSubField;
use symphonia_core::meta::{Chapter, RawValue, Tag, Visual};

use lazy_static::lazy_static;
use log::warn;
use smallvec::SmallVec;

use crate::id3v2::sub_fields::*;
use crate::id3v2::unsync::{decode_synchsafe, decode_unsynchronisation, read_syncsafe_leq32};
use crate::utils::inflate::zlib_decompress;
use crate::utils::std_tag::*;

mod readers;

use readers::*;

// The following is a list of all standardized ID3v2.x frames for all ID3v2 major versions and their
// implementation status ("S" column) in Symphonia.
//
// ID3v2.2 uses 3 character frame identifiers as opposed to the 4 character identifiers used in
// subsequent versions. This table may be used to map equivalent frames between the two versions.
//
// All ID3v2.3 frames are officially part of ID3v2.4 with the exception of those marked "n/a".
// However, it is likely that ID3v2.3-only frames appear in some real-world ID3v2.4 tags.
//
// -   ----   ----   ----   --------------------   -------------------------------------------------
// S   v2.2   v2.3   v2.4   StandardTag            Description
// -   ----   ----   ----   --------------------   -------------------------------------------------
// x   CRA    AENC                                 Audio encryption
// x   CRM                                         Encrypted meta frame
// x   PIC    APIC          n/a                    Attached picture
//                   ASPI   n/a                    Audio seek point index
// x          ATXT                                 Audio text frame
// x          CHAP          n/a                    Chapter
// x   COM    COMM          Comment                Comments
// x          COMR                                 Commercial frame
// x          CTOC          n/a                    Table of contents
// x          ENCR                                 Encryption method registration
// x   EQU    EQUA                                 Equalisation
// x                 EQU2                          Equalisation (2)
// x   ETC    ETCO                                 Event timing codes
// x   GEO    GEOB                                 General encapsulated object
// x          GRID                                 Group identification registration
// x   IPL    IPLS   TIPL   many                   Involved people list
// x   LNK    LINK                                 Linked information
// x   MCI    MCDI          CdToc                  Music CD identifier
//     MLL    MLLT          n/a                    MPEG location lookup table
// x          OWNE                                 Ownership frame
// x          PRIV                                 Private frame
// x   CNT    PCNT          PlayCounter            Play counter
// x   POP    POPM          Rating                 Popularimeter
// x          POSS                                 Position synchronisation frame
// x   BUF    RBUF                                 Recommended buffer size
// x   RVA    RVAD                                 Relative volume adjustment
// x                 RVA2                          Relative volume adjustment (2)
// x   REV    RVRB                                 Reverb
// x                 SEEK                          Seek frame
// x                 SIGN                          Signature frame
// x   SLT    SYLT                                 Synchronized lyric/text
// x   STC    SYTC                                 Synchronized tempo codes
// x   TAL    TALB          Album                  Album/Movie/Show title
// x   TBP    TBPM          Bpm                    BPM (beats per minute)
// x   TCM    TCOM          Composer               Composer
// x   TCO    TCON          Genre                  Content type
// x   TCR    TCOP          Copyright              Copyright message
// x   TDA    TDAT          Date                   Date
// x                 TDEN   EncodingDate           Encoding time
// x   TDY    TDLY                                 Playlist delay
// x                 TDOR   OriginalDate           Original release time
// x                 TDRC   Date                   Recording date
// x                 TDRL   ReleaseDate            Release time
// x                 TDTG   TaggingDate            Tagging time
// x   TEN    TENC          EncodedBy              Encoded by
// x   TXT    TEXT          Writer                 Lyricist/Text writer
// x   TFT    TFLT                                 File type
// x   TIM    TIME    n/a   Date                   Time
// x   TT1    TIT1          Grouping               Content group description
// x   TT2    TIT2          TrackTitle             Title/songname/content description
// x   TT3    TIT3          TrackSubtitle          Subtitle/Description refinement
// x   TKE    TKEY          InitialKey             Initial key
// x   TLA    TLAN          Language               Language(s)
// x   TLE    TLEN                                 Length
// x                 TMCL                          Musician credits list
// x   TMT    TMED          MediaFormat            Media type
// x                 TMOO   Mood                   Mood
// x   TOT    TOAL          OriginalAlbum          Original album/movie/show title
// x   TOF    TOFN          OriginalFile           Original filename
// x   TOL    TOLY          OriginalWriter         Original lyricist(s)/text writer(s)
// x   TOA    TOPE          OriginalArtist         Original artist(s)/performer(s)
// x   TOR    TORY   n/a    OriginalDate           Original release year
// x          TOWN          Owner                  File owner/licensee
// x   TP1    TPE1          Artist                 Lead performer(s)/Soloist(s)
// x   TP2    TPE2          AlbumArtist            Band/orchestra/accompaniment
// x   TP3    TPE3          Performer              Conductor/performer refinement
// x   TP4    TPE4          Remixer                Interpreted, remixed, or otherwise modified by
// x   TPA    TPOS          TrackNumber            Part of a set
// x                 TPRO   ProductionCopyright    Produced notice (production copyright)
// x   TPB    TPUB          Label                  Publisher
// x   TRK    TRCK          TrackNumber            Track number/Position in set
// x   TRD    TRDA   n/a    Date                   Recording dates
// x          TRSN          InternetRadioName      Internet radio station name
// x          TRSO          InternetRadioOwner     Internet radio station owner
// x                 TSOA   SortAlbum              Album sort order
// x                 TSOP   SortArtist             Performer sort order
// x                 TSOT   SortTrackTitle         Title sort order
// x   TSI    TSIZ   n/a                           Size
// x   TRC    TSRC          IdentIsrc              ISRC (international standard recording code)
// x   TSS    TSSE          Encoder                Software/Hardware and settings used for encoding
// x                 TSST   DiscSubtitle           Disc/Set subtitle
// x   TYE    TYER   n/a    Date                   Year
// x   TXX    TXXX                                 User defined text information frame
// x   UFI    UFID                                 Unique file identifier
// x          USER          TermsOfUse             Terms of use
// x   ULT    USLT          Lyrics                 Unsynchronized lyric/text transcription
// x   WCM    WCOM          UrlPurchase            Commercial information
// x   WCP    WCOP          UrlCopyright           Copyright/Legal information
// x   WAF    WOAF          UrlOfficial            Official audio file webpage
// x   WAR    WOAR          UrlArtist              Official artist/performer webpage
// x   WAS    WOAS          UrlSource              Official audio source webpage
// x          WORS          UrlInternetRadio       Official internet radio station homepage
// x          WPAY          UrlPayment             Payment
// x   WPB    WPUB          UrlLabel               Publishers official webpage
// x   WXX    WXXX          Url                    User defined URL link frame
// x          GRP1          Grouping               (Apple iTunes) Grouping
// x          MVNM          MovementName           (Apple iTunes) Movement name
// x          MVIN          MovementNumber         (Apple iTunes) Movement number
// x   PCS    PCST          Podcast                (Apple iTunes) Podcast flag
// x          TCAT          PodcastCategory        (Apple iTunes) Podcast category
// x          TDES          PodcastDescription     (Apple iTunes) Podcast description
// x          TGID          IdentPodcast           (Apple iTunes) Podcast identifier
// x          TKWD          PodcastKeywords        (Apple iTunes) Podcast keywords
// x          WFED          UrlPodcast             (Apple iTunes) Podcast url
// x   TST                  SortTrackTitle         (Apple iTunes) Title sort order
// x   TSP                  SortArtist             (Apple iTunes) Artist order order
// x   TSA                  SortAlbum              (Apple iTunes) Album sort order
// x   TS2    TSO2          SortAlbumArtist        (Apple iTunes) Album artist sort order
// x   TSC    TSOC          SortComposer           (Apple iTunes) Composer sort order
// x   TCP    TCMP          Compilation            (Apple iTunes) Compilation flag
//
// Information on these frames can be found at:
//
//     ID3v2.2: http://id3.org/id3v2-00
//     ID3v2.3: http://id3.org/d3v2.3.0
//     ID3v2.4: http://id3.org/id3v2.4.0-frames

/// An ID3v2 chapter.
#[derive(Clone, Debug)]
pub struct Id3v2Chapter {
    // The chapter identifier.
    pub id: String,
    /// A counter indicating the order the chapter frame was read.
    pub read_order: usize,
    /// The chapter contents.
    pub chapter: Chapter,
}

/// An ID3v2 table of contents describes different sections and chapters of an audio stream.
#[derive(Clone, Debug, Default)]
pub struct Id3v2TableOfContents {
    /// The table of contents identifier.
    pub id: String,
    /// Indicates if this is the top-level table of contents frame. Only one table of contents
    /// frame should be marked top-level, and not be a child of any other frame.
    pub top_level: bool,
    /// Indicates if the entries should be played as a continuous ordered sequence or played
    /// individually.
    ///
    /// TODO: It is not clear if this is useful.
    #[allow(dead_code)]
    pub ordered: bool,
    /// The identifiers of the items that belong to this table of contents. These may identify
    /// a chapter or another table of contents.
    pub items: Vec<String>,
    /// The tags associated with this table of contents.
    pub tags: Vec<Tag>,
    /// The visuals associated with this table of contents.
    pub visuals: Vec<Visual>,
}

/// The result of parsing a frame.
pub enum FrameResult {
    /// The frame was skipped.
    Skipped,
    /// Padding was encountered instead of a frame. The remainder of the ID3v2 tag may be skipped.
    Padding,
    /// A frame was parsed and yielded a single `Tag`.
    Tag(Tag),
    /// A frame was parsed and yielded a single `Visual`.
    Visual(Visual),
    /// A frame was parsed and yielded many `Tag`s.
    MultipleTags(SmallVec<[Tag; 2]>),
    /// A frame was parsed and yielded a chapter.
    Chapter(Id3v2Chapter),
    /// A frame was parsed and yielded a table of contents.
    TableOfContents(Id3v2TableOfContents),
}

/// Gets the minimum frame size for a major version of an ID3v2.
pub fn min_frame_size(major_version: u8) -> u64 {
    match major_version {
        2 => 6,
        3 | 4 => 10,
        _ => unreachable!("id2v3: unexpected version"),
    }
}

lazy_static! {
    pub(super) static ref LEGACY_FRAME_MAP: HashMap<&'static [u8; 3], &'static [u8; 4]> = {
        let mut m = HashMap::new();
        m.insert(b"BUF", b"RBUF");
        m.insert(b"CNT", b"PCNT");
        m.insert(b"COM", b"COMM");
        m.insert(b"CRA", b"AENC");
        m.insert(b"CRM", b"CRM_"); // Maps to pseudo-ID3v2.4 frame.
        m.insert(b"EQU", b"EQUA");
        m.insert(b"ETC", b"ETCO");
        m.insert(b"GEO", b"GEOB");
        m.insert(b"IPL", b"IPLS");
        m.insert(b"LNK", b"LINK");
        m.insert(b"MCI", b"MCDI");
        m.insert(b"MLL", b"MLLT");
        m.insert(b"PCS", b"PCST");
        m.insert(b"PIC", b"APIC");
        m.insert(b"POP", b"POPM");
        m.insert(b"REV", b"RVRB");
        m.insert(b"RVA", b"RVAD");
        m.insert(b"SLT", b"SYLT");
        m.insert(b"STC", b"SYTC");
        m.insert(b"TAL", b"TALB");
        m.insert(b"TBP", b"TBPM");
        m.insert(b"TCM", b"TCOM");
        m.insert(b"TCO", b"TCON");
        m.insert(b"TCP", b"TCMP");
        m.insert(b"TCR", b"TCOP");
        m.insert(b"TDA", b"TDAT");
        m.insert(b"TDY", b"TDLY");
        m.insert(b"TEN", b"TENC");
        m.insert(b"TFT", b"TFLT");
        m.insert(b"TIM", b"TIME");
        m.insert(b"TKE", b"TKEY");
        m.insert(b"TLA", b"TLAN");
        m.insert(b"TLE", b"TLEN");
        m.insert(b"TMT", b"TMED");
        m.insert(b"TOA", b"TOPE");
        m.insert(b"TOF", b"TOFN");
        m.insert(b"TOL", b"TOLY");
        m.insert(b"TOR", b"TORY");
        m.insert(b"TOT", b"TOAL");
        m.insert(b"TP1", b"TPE1");
        m.insert(b"TP2", b"TPE2");
        m.insert(b"TP3", b"TPE3");
        m.insert(b"TP4", b"TPE4");
        m.insert(b"TPA", b"TPOS");
        m.insert(b"TPB", b"TPUB");
        m.insert(b"TRC", b"TSRC");
        m.insert(b"TRD", b"TRDA");
        m.insert(b"TRK", b"TRCK");
        m.insert(b"TS2", b"TSO2");
        m.insert(b"TSA", b"TSOA");
        m.insert(b"TSC", b"TSOC");
        m.insert(b"TSI", b"TSIZ");
        m.insert(b"TSP", b"TSOP");
        m.insert(b"TSS", b"TSSE");
        m.insert(b"TST", b"TSOT");
        m.insert(b"TT1", b"TIT1");
        m.insert(b"TT2", b"TIT2");
        m.insert(b"TT3", b"TIT3");
        m.insert(b"TXT", b"TEXT");
        m.insert(b"TXX", b"TXXX");
        m.insert(b"TYE", b"TYER");
        m.insert(b"UFI", b"UFID");
        m.insert(b"ULT", b"USLT");
        m.insert(b"WAF", b"WOAF");
        m.insert(b"WAR", b"WOAR");
        m.insert(b"WAS", b"WOAS");
        m.insert(b"WCM", b"WCOM");
        m.insert(b"WCP", b"WCOP");
        m.insert(b"WPB", b"WPUB");
        m.insert(b"WXX", b"WXXX");
        m
    };
}

lazy_static! {
    static ref FRAME_READERS: FrameReaderMap = {
            let mut m: FrameReaderMap = HashMap::new();
            m.insert(b"AENC", (read_aenc_frame as FrameReader, None));
            m.insert(b"APIC", (read_apic_frame, None));
            m.insert(b"ASPI", (read_raw_frame, None)); // Binary, intentionally not parsed.
            m.insert(b"ATXT", (read_atxt_frame, None));
            m.insert(b"CHAP", (read_chap_frame, None));
            m.insert(b"COMM", (read_comm_frame, None));
            m.insert(b"COMR", (read_comr_frame, None));
            m.insert(b"CRM_", (read_crm_frame, None)); // Pseudo-frame to support ID3v2.2 frame.
            m.insert(b"CTOC", (read_ctoc_frame, None));
            m.insert(b"ENCR", (read_encr_frame, None));
            m.insert(b"EQU2", (read_equ2_frame, None));
            m.insert(b"EQUA", (read_raw_frame, None));
            m.insert(b"ETCO", (read_etco_frame, None));
            m.insert(b"GEOB", (read_geob_frame, None));
            m.insert(b"GRID", (read_grid_frame, None));
            m.insert(b"IPLS", (read_tipl_frame, None));
            m.insert(b"LINK", (read_raw_frame, None));
            m.insert(b"MCDI", (read_mcdi_frame, None));
            m.insert(b"MLLT", (read_raw_frame, None)); // Binary, intentionally not parsed.
            m.insert(b"OWNE", (read_owne_frame, None));
            m.insert(b"PCNT", (read_pcnt_frame, None));
            m.insert(b"POPM", (read_popm_frame, None));
            m.insert(b"POSS", (read_poss_frame, None));
            m.insert(b"PRIV", (read_priv_frame, None));
            m.insert(b"RBUF", (read_raw_frame, None));
            m.insert(b"RVA2", (read_rva2_frame, None));
            m.insert(b"RVAD", (read_raw_frame, None));
            m.insert(b"RVRB", (read_raw_frame, None));
            m.insert(b"SEEK", (skip_frame, None));
            m.insert(b"SIGN", (read_sign_frame, None));
            m.insert(b"SYLT", (read_sylt_frame, None));
            m.insert(b"SYTC", (read_sytc_frame, None));
            m.insert(b"TALB", (read_text_frame, Some(parse_album)));
            m.insert(b"TBPM", (read_text_frame, Some(parse_bpm)));
            m.insert(b"TCMP", (read_text_frame, Some(parse_compilation)));
            m.insert(b"TCOM", (read_text_frame, Some(parse_composer)));
            m.insert(b"TCON", (read_text_frame, Some(parse_id3v2_genre)));
            m.insert(b"TCOP", (read_text_frame, Some(parse_copyright)));
            m.insert(b"TDAT", (read_text_frame, None)); // DDMM, combined with TYER by the tag reader.
            m.insert(b"TDEN", (read_text_frame, Some(parse_encoding_date)));
            m.insert(b"TDLY", (read_text_frame, None));
            m.insert(b"TDOR", (read_text_frame, Some(parse_original_release_date)));
            m.insert(b"TDRC", (read_text_frame, Some(parse_recording_date)));
            m.insert(b"TDRL", (read_text_frame, Some(parse_release_time)));
            m.insert(b"TDTG", (read_text_frame, Some(parse_tagging_date)));
            m.insert(b"TENC", (read_text_frame, Some(parse_encoded_by)));
            m.insert(b"TEXT", (read_text_frame, Some(parse_lyricist)));
            m.insert(b"TFLT", (read_text_frame, None));
            m.insert(b"TIME", (read_text_frame, Some(parse_recording_time)));
            m.insert(b"TIPL", (read_tipl_frame, None));
            m.insert(b"TIT1", (read_text_frame, Some(parse_grouping)));
            m.insert(b"TIT2", (read_text_frame, Some(parse_track_title)));
            m.insert(b"TIT3", (read_text_frame, Some(parse_track_subtitle)));
            m.insert(b"TKEY", (read_text_frame, Some(parse_initial_key)));
            m.insert(b"TLAN", (read_text_frame, Some(parse_language)));
            m.insert(b"TLEN", (read_text_frame, None));
            m.insert(b"TMCL", (read_tmcl_frame, None));
            m.insert(b"TMED", (read_text_frame, Some(parse_media_format)));
            m.insert(b"TMOO", (read_text_frame, Some(parse_mood)));
            m.insert(b"TOAL", (read_text_frame, Some(parse_original_album)));
            m.insert(b"TOFN", (read_text_frame, Some(parse_original_file)));
            m.insert(b"TOLY", (read_text_frame, Some(parse_original_lyricist)));
            m.insert(b"TOPE", (read_text_frame, Some(parse_original_artist)));
            m.insert(b"TORY", (read_text_frame, Some(parse_original_release_year)));
            m.insert(b"TOWN", (read_text_frame, Some(parse_owner)));
            m.insert(b"TPE1", (read_text_frame, Some(parse_artist)));
            m.insert(b"TPE2", (read_text_frame, Some(parse_album_artist)));
            m.insert(b"TPE3", (read_text_frame, Some(parse_conductor)));
            m.insert(b"TPE4", (read_text_frame, Some(parse_remixer)));
            m.insert(b"TPOS", (read_text_frame, Some(parse_disc_number)));
            m.insert(b"TPRO", (read_text_frame, Some(parse_production_copyright)));
            m.insert(b"TPUB", (read_text_frame, Some(parse_label)));
            m.insert(b"TRCK", (read_text_frame, Some(parse_track_number)));
            m.insert(b"TRDA", (read_text_frame, None)); // Free-form recording dates.
            m.insert(b"TRSN", (read_text_frame, Some(parse_internet_radio_name)));
            m.insert(b"TRSO", (read_text_frame, Some(parse_internet_radio_owner)));
            m.insert(b"TSIZ", (read_text_frame, None));
            m.insert(b"TSOA", (read_text_frame, Some(parse_sort_album)));
            m.insert(b"TSOP", (read_text_frame, Some(parse_sort_artist)));
            m.insert(b"TSOT", (read_text_frame, Some(parse_sort_track_title)));
            m.insert(b"TSRC", (read_text_frame, Some(parse_ident_isrc)));
            m.insert(b"TSSE", (read_text_frame, Some(parse_encoder)));
            m.insert(b"TSST", (read_text_frame, Some(parse_disc_subtitle)));
            m.insert(b"TXXX", (read_txxx_frame, None));
            m.insert(b"TYER", (read_text_frame, Some(parse_recording_year)));
            m.insert(b"UFID", (read_ufid_frame, None));
            m.insert(b"USER", (read_user_frame, None));
            m.insert(b"USLT", (read_uslt_frame, None));
            m.insert(b"WCOM", (read_url_frame, Some(parse_url_purchase)));
            m.insert(b"WCOP", (read_url_frame, Some(parse_url_copyright)));
            m.insert(b"WOAF", (read_url_frame, Some(parse_url_official)));
            m.insert(b"WOAR", (read_url_frame, Some(parse_url_artist)));
            m.insert(b"WOAS", (read_url_frame, Some(parse_url_source)));
            m.insert(b"WORS", (read_url_frame, Some(parse_url_internet_radio)));
            m.insert(b"WPAY", (read_url_frame, Some(parse_url_payment)));
            m.insert(b"WPUB", (read_url_frame, Some(parse_url_label)));
            m.insert(b"WXXX", (read_wxxx_frame, Some(parse_url)));
            // Apple iTunes frames
            m.insert(b"PCST", (read_text_frame, Some(parse_podcast_flag)));
            m.insert(b"GRP1", (read_text_frame, Some(parse_grouping)));
            m.insert(b"MVIN", (read_text_frame, Some(parse_movement_number)));
            m.insert(b"MVNM", (read_text_frame, Some(parse_movement_name)));
            m.insert(b"TCAT", (read_text_frame, Some(parse_podcast_category)));
            m.insert(b"TDES", (read_text_frame, Some(parse_podcast_description)));
            m.insert(b"TGID", (read_text_frame, Some(parse_ident_podcast)));
            m.insert(b"TKWD", (read_text_frame, Some(parse_podcast_keywords)));
            m.insert(b"TSO2", (read_text_frame, Some(parse_sort_album_artist)));
            m.insert(b"TSOC", (read_text_frame, Some(parse_sort_composer)));
            m.insert(b"WFED", (read_text_frame, Some(parse_url_podcast)));
            m
        };
}

/// Validates that a frame id only contains uppercase letters (A-Z), and digits (0-9).
pub(super) fn validate_frame_id(id: &[u8]) -> bool {
    // Only frame IDs with 3 or 4 characters are valid.
    if id.len() != 4 && id.len() != 3 {
        return false;
    }

    id.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Gets a slice of ASCII bytes as a string slice.
///
/// Assumes the bytes are valid ASCII characters. Panics otherwise.
fn from_ascii(id: &[u8]) -> &str {
    std::str::from_utf8(id).expect("ascii only")
}

/// The maximum number of bytes a single compressed frame body may decompress to.
const MAX_DECOMPRESSED_FRAME_SIZE: usize = 32 * 1024 * 1024;

/// Decompress the zlib-compressed body of a frame.
///
/// `indicated_size` is the decompressed size declared by the frame, if any. It is untrusted, but
/// the decompressed body is not permitted to exceed it, and is always bounded by
/// `MAX_DECOMPRESSED_FRAME_SIZE` regardless.
fn inflate_frame_body(data: &[u8], indicated_size: Option<u32>) -> Option<Vec<u8>> {
    let max_len = match indicated_size {
        Some(size) => (size as usize).min(MAX_DECOMPRESSED_FRAME_SIZE),
        None => MAX_DECOMPRESSED_FRAME_SIZE,
    };

    // An empty frame body is not allowed.
    zlib_decompress(data, max_len).filter(|buf| !buf.is_empty())
}

/// Get the default frame reader for unknown frames.
fn null_frame_reader() -> (FrameReader, Option<RawTagParser>) {
    (read_raw_frame, None)
}

/// Find a frame reader and optional raw tag parser for modern ID3v2.3+ frames.
fn find_frame_reader(id: [u8; 4]) -> (FrameReader, Option<RawTagParser>) {
    FRAME_READERS.get(&id).map(|a| a.to_owned()).unwrap_or_else(|| null_frame_reader())
}

/// Find a frame reader and optional raw tag parser for legacy ID3v2.2 frames by finding an
/// equivalent modern ID3v2.3+ frame reader.
fn find_legacy_frame_reader(id: [u8; 3]) -> (FrameReader, Option<RawTagParser>) {
    match LEGACY_FRAME_MAP.get(&id) {
        Some(id) => find_frame_reader(**id),
        _ => null_frame_reader(),
    }
}

/// Gets the bytes of a frame stream that have not been read yet, without consuming them.
fn peek_remaining<'a>(reader: &mut BufReader<'a>) -> &'a [u8] {
    let rest = reader.read_buf_bytes_available_ref();
    *reader = BufReader::new(rest);
    rest
}

/// Returns `true` if `rest`, the bytes of a tag that follow a frame, are consistent with the frame
/// having ended correctly: the end of the tag, a frame header, or padding.
fn is_frame_boundary(rest: &[u8], major_version: u8) -> bool {
    let id_len = if major_version == 2 { 3 } else { 4 };

    // The end of the tag, or too few bytes remain for another frame.
    rest.len() < min_frame_size(major_version) as usize
        || validate_frame_id(&rest[..id_len])
        || rest.iter().all(|&b| b == 0)
}

/// Skip over a frame body of `size` bytes if, and only if, the size is plausible: it does not
/// overrun the tag, and is followed by another frame, padding, or the end of the tag. Returns
/// `true` if the body was skipped.
fn try_skip_frame(reader: &mut BufReader<'_>, major_version: u8, size: u64) -> bool {
    let rest = peek_remaining(reader);

    match usize::try_from(size) {
        Ok(size) if size <= rest.len() && is_frame_boundary(&rest[size..], major_version) => {
            reader.ignore_bytes(size as u64).is_ok()
        }
        _ => false,
    }
}

/// Skip a frame that has a malformed header (e.g., unused flag bits are set) but a plausible size,
/// so that the frames following it can still be read. If the size is not plausible, the structure
/// of the tag has been lost and an error is returned.
fn skip_malformed_frame(
    reader: &mut BufReader<'_>,
    major_version: u8,
    id: &[u8],
    size: u64,
    reason: &str,
) -> Result<FrameResult> {
    if try_skip_frame(reader, major_version, size) {
        warn!("'{}' was skipped because {reason}", from_ascii(id));
        Ok(FrameResult::Skipped)
    }
    else {
        decode_error("id3v2: the frame header is malformed and the frame cannot be skipped")
    }
}

/// Handle a frame ID that is not valid, and not all 0s. The frame is skipped if it appears to be
/// a frame with a plausible size, otherwise it is assumed to be non-conforming padding.
fn recover_from_invalid_frame_id(
    reader: &mut BufReader<'_>,
    major_version: u8,
    id: &[u8],
    size: u64,
) -> FrameResult {
    if try_skip_frame(reader, major_version, size) {
        warn!("a frame with the invalid id {id:02x?} was skipped");
        FrameResult::Skipped
    }
    else {
        // As per the specification, padding should be all 0s, but there are some tags which don't
        // obey the specification.
        warn!("padding bytes not zero");
        FrameResult::Padding
    }
}

/// Read an ID3v2.2 frame.
pub fn read_id3v2p2_frame(reader: &mut BufReader<'_>, depth: u8) -> Result<FrameResult> {
    let id = reader.read_triple_bytes()?;

    // As per the specification, padding is all 0s.
    if id == [0, 0, 0] {
        return Ok(FrameResult::Padding);
    }

    let size = u64::from(reader.read_be_u24()?);

    // Check if the frame id contains valid characters. If it does not, then either the frame is
    // not valid, or the rest of the tag is padding.
    if !validate_frame_id(&id) {
        return Ok(recover_from_invalid_frame_id(reader, 2, &id, size));
    }

    // Find a reader for the frame.
    let (read_frame, raw_tag_parser) = find_legacy_frame_reader(id);

    // A frame must be atleast 1 byte as per the specification.
    if size == 0 {
        warn!("'{}' was skipped because it has a size of 0", from_ascii(&id));
        return Ok(FrameResult::Skipped);
    }

    // Read the frame body.
    let data = reader.read_buf_bytes_ref(size as usize)?;

    // Prepare frame information for the frame reader.
    let info = FrameInfo::new(&id, 2, depth, raw_tag_parser);

    // An error while reading the frame from the frame buffer is not fatal.
    match read_frame(BufReader::new(data), &info) {
        Ok(result) => Ok(result),
        Err(err) => {
            // On error, skip the frame.
            warn!("{err}");
            Ok(FrameResult::Skipped)
        }
    }
}

/// Read an ID3v2.3 frame.
pub fn read_id3v2p3_frame(reader: &mut BufReader<'_>, depth: u8) -> Result<FrameResult> {
    let id = reader.read_quad_bytes()?;

    // As per the specification, padding is all 0s.
    if id == [0, 0, 0, 0] {
        return Ok(FrameResult::Padding);
    }

    // The size of the frame after encryption, compression, and unsynchronisation.
    let size = reader.read_be_u32()?;

    // Frame-specific flags.
    let flags = reader.read_be_u16()?;

    // Check if the frame id contains valid characters. If it does not, then either the frame is
    // not valid, or the rest of the tag is padding.
    if !validate_frame_id(&id) {
        return Ok(recover_from_invalid_frame_id(reader, 3, &id, u64::from(size)));
    }

    // Unused flag bits must be cleared. A frame that does not obey this is skipped, if the frames
    // that follow it can be found.
    if flags & 0x1f1f != 0x0 {
        return skip_malformed_frame(
            reader,
            3,
            &id,
            u64::from(size),
            "unused flag bits are not cleared",
        );
    }

    // Frame-specific flags that are important for reading.
    let is_compressed = flags & 0x80 != 0;
    let is_encrypted = flags & 0x40 != 0;
    let is_grouped = flags & 0x20 != 0;

    // When some flags are set, the frame header is extended with additional fields. Calculate the
    // size of these fields.
    let flag_data_size = if is_compressed { 4 } else { 0 } // 4-byte decompressed size.
        + if is_encrypted { 1 } else { 0 } // 1-byte encryption ID.
        + if is_grouped { 1 } else { 0 }; // 1-byte group ID.

    // If the frame size is too small for the extended header, the frame is malformed.
    if size < flag_data_size {
        return skip_malformed_frame(
            reader,
            3,
            &id,
            u64::from(size),
            "it is too small for its flags",
        );
    }

    // The size of the frame's body.
    let data_size = size - flag_data_size;

    // If compression is enabled, read the decompressed size of the frame.
    let decompressed_size = if is_compressed { Some(reader.read_be_u32()?) } else { None };

    // If encryption is enabled, read the encryption ID. A sub-field indicating the frame is
    // encrypted, and its encryption ID will be added to the tag.
    let encryption_id = if is_encrypted { Some(reader.read_byte()?) } else { None };

    // If frame grouping is enabled, read the group ID of the frame. A sub-field indicating the
    // group will be added to the tag.
    let group_id = if is_grouped { Some(reader.read_byte()?) } else { None };

    // A zero-length frame body is not allowed, but can be skipped.
    if data_size == 0 {
        warn!("'{}' was skipped because it has a size of 0", from_ascii(&id));
        return Ok(FrameResult::Skipped);
    }

    // Read the frame body.
    let data = reader.read_buf_bytes_ref(data_size as usize)?;

    // If the frame body has been compressed, decompress it. Compression is applied before
    // encryption, so an encrypted frame body cannot be decompressed.
    let decompressed;

    let data = if is_compressed && !is_encrypted {
        match inflate_frame_body(data, decompressed_size) {
            Some(buf) => {
                decompressed = buf;
                &decompressed[..]
            }
            None => {
                warn!("'{}' was skipped because it could not be decompressed", from_ascii(&id));
                return Ok(FrameResult::Skipped);
            }
        }
    }
    else {
        data
    };

    // Find a reader for the frame. If the frame is encrypted, then the frame is provided as a
    // binary buffer.
    let (read_frame, raw_tag_parser) =
        if !is_encrypted { find_frame_reader(id) } else { null_frame_reader() };

    // Prepare frame information for the frame reader.
    let info = FrameInfo::new(&id, 3, depth, raw_tag_parser);

    // Read the frame from the frame buffer. An error here is not fatal.
    match read_frame(BufReader::new(data), &info) {
        Ok(mut result) => {
            // Add the sub-fields to the tag if the frame is grouped or encrypted.
            if is_grouped || is_encrypted {
                append_tag_sub_fields(&mut result, group_id, encryption_id);
            }
            Ok(result)
        }
        Err(err) => {
            // On error, skip the frame.
            warn!("{err}");
            Ok(FrameResult::Skipped)
        }
    }
}

/// Determine the size of an ID3v2.4 frame from its 4 size bytes.
///
/// The size should be a syncsafe integer, but a number of widely used writers store a plain
/// big-endian integer instead. `after_header` are the bytes of the tag that follow the frame
/// header. Like other readers, the size is interpreted as syncsafe unless that cannot be correct:
///
///  * If any size byte has its most significant bit set, the size cannot be syncsafe.
///  * If the syncsafe size does not end at a frame, padding, or the end of the tag, but the plain
///    size does, then the plain size is used.
pub(super) fn id3v2p4_frame_size(raw: [u8; 4], after_header: &[u8]) -> u32 {
    let plain = u32::from_be_bytes(raw);

    if raw.iter().any(|b| b & 0x80 != 0) {
        return plain;
    }

    let syncsafe = decode_synchsafe(&raw);

    // The two interpretations are the same for sizes below 128.
    if plain == syncsafe {
        return syncsafe;
    }

    let ends_at_boundary = |size: u32| {
        after_header.get(size as usize..).is_some_and(|rest| is_frame_boundary(rest, 4))
    };

    if !ends_at_boundary(syncsafe) && ends_at_boundary(plain) { plain } else { syncsafe }
}

/// Read an ID3v2.4 frame.
pub fn read_id3v2p4_frame(reader: &mut BufReader<'_>, depth: u8) -> Result<FrameResult> {
    let id = reader.read_quad_bytes()?;

    // As per the specification, padding is all 0s.
    if id == [0, 0, 0, 0] {
        return Ok(FrameResult::Padding);
    }

    // The size of the frame after encryption, compression, and unsynchronisation.
    let size_bytes = reader.read_quad_bytes()?;

    // Frame-specific flags.
    let flags = reader.read_be_u16()?;

    let size = id3v2p4_frame_size(size_bytes, peek_remaining(reader));

    // Check if the frame id contains valid characters. If it does not, then either the frame is
    // not valid, or the rest of the tag is padding.
    if !validate_frame_id(&id) {
        return Ok(recover_from_invalid_frame_id(reader, 4, &id, u64::from(size)));
    }

    // Unused flag bits must be cleared. A frame that does not obey this is skipped, if the frames
    // that follow it can be found.
    if flags & 0x8fb0 != 0x0 {
        return skip_malformed_frame(
            reader,
            4,
            &id,
            u64::from(size),
            "unused flag bits are not cleared",
        );
    }

    // Frame-specific flags that are important for reading.
    let is_grouped = flags & 0x40 != 0;
    let is_compressed = flags & 0x08 != 0;
    let is_encrypted = flags & 0x04 != 0;
    let is_unsynchronised = flags & 0x2 != 0;
    let has_indicated_size = flags & 0x1 != 0;

    // A compressed frame should have a data length indicator that gives the decompressed size.
    // Do not rely on it being present, but warn if it is not.
    if is_compressed && !has_indicated_size {
        warn!("'{}' is compressed without a data length indicator", from_ascii(&id));
    }

    // When some flags are set, the frame header is extended with additional fields. Calculate the
    // size of these fields.
    let flag_data_size = if is_grouped { 1 } else { 0 } // 1-byte group ID.
        + if is_encrypted { 1 } else { 0 } // 1-byte encryption ID.
        + if has_indicated_size { 4 } else { 0 }; // 4-byte data length indicator.

    // If the frame size is too small for the extended header, the frame is malformed.
    if size < flag_data_size {
        return skip_malformed_frame(
            reader,
            4,
            &id,
            u64::from(size),
            "it is too small for its flags",
        );
    }

    // The size of the frame's body.
    let data_size = size - flag_data_size;

    // Frame group identifier byte. Used to group a set of frames. The frame group will be added as
    // a sub-field to all produced tags.
    let group_id = if is_grouped { Some(reader.read_byte()?) } else { None };

    // Frame encryption flag. Encryption is vendor-specific. Therefore, an encrypted frame will only
    // be provided as a binary buffer. A sub-field indicating the frame is encrypted will be added.
    let encryption_id = if is_encrypted { Some(reader.read_byte()?) } else { None };

    // The data length indicator is optional in the frame header. This field indicates the original
    // size of the frame body before compression, encryption, and/or unsynchronisation. It is
    // mandatory if compression is used, but only encouraged for unsynchronisation, and optional for
    // encryption.
    //
    // The indicated size will be added to all produced tags as a sub-field if the frame is
    // encrypted.
    let indicated_size =
        if has_indicated_size { Some(read_syncsafe_leq32(reader, 28)?) } else { None };

    // A zero-length frame body is not allowed, but can be skipped.
    if data_size == 0 {
        warn!("'{}' was skipped because it has a size of 0", from_ascii(&id));
        return Ok(FrameResult::Skipped);
    }

    // Read the frame body.
    let data = reader.read_buf_bytes_ref(data_size as usize)?;

    // Find a reader for the frame. If the frame is encrypted, then the frame is provided as a
    // binary buffer.
    let (read_frame, raw_tag_parser) =
        if !is_encrypted { find_frame_reader(id) } else { null_frame_reader() };

    // Prepare frame information for the frame reader.
    let info = FrameInfo::new(&id, 4, depth, raw_tag_parser);

    // If the frame body has been unsynchronised, decode the unsynchronised data back to it's
    // unencoded form before parsing.
    let mut unsynchronised;

    let body: &[u8] = if is_unsynchronised {
        unsynchronised = data.to_vec();
        decode_unsynchronisation(&mut unsynchronised)
    }
    else {
        data
    };

    // If the frame body has been compressed, decompress it. Compression is applied before
    // encryption, so an encrypted frame body cannot be decompressed.
    let decompressed;

    let body = if is_compressed && !is_encrypted {
        match inflate_frame_body(body, indicated_size) {
            Some(buf) => {
                decompressed = buf;
                &decompressed[..]
            }
            None => {
                warn!("'{}' was skipped because it could not be decompressed", from_ascii(&id));
                return Ok(FrameResult::Skipped);
            }
        }
    }
    else {
        body
    };

    // Read the frame.
    let result = read_frame(BufReader::new(body), &info);

    // An error while reading the frame from the frame buffer is not fatal.
    match result {
        Ok(mut result) => {
            // Add the sub-fields to the tag if the frame is grouped or encrypted.
            if is_grouped || is_encrypted {
                append_tag_sub_fields(&mut result, group_id, encryption_id);
            }
            Ok(result)
        }
        Err(err) => {
            // On error, skip the frame.
            warn!("{err}");
            Ok(FrameResult::Skipped)
        }
    }
}

fn append_tag_sub_fields(result: &mut FrameResult, grp_id: Option<u8>, enc_id: Option<u8>) {
    let add_sub_fields = |tag: &mut Tag| {
        // Take the existing boxed sub-fields, and turn it into a vector. Or, create a new
        // vector.
        let mut sub_fields = tag.raw.sub_fields.take().unwrap_or_default().into_vec();

        if let Some(id) = grp_id {
            sub_fields.push(RawTagSubField::new(GROUP_ID, RawValue::from(id)));
        }

        if let Some(id) = enc_id {
            sub_fields.push(RawTagSubField::new(ENCRYPTION_METHOD_ID, RawValue::from(id)));
        }

        // Put back the extended sub-fields.
        tag.raw.sub_fields.replace(sub_fields.into_boxed_slice());
    };

    match result {
        FrameResult::Tag(tag) => add_sub_fields(tag),
        FrameResult::MultipleTags(tags) => tags.iter_mut().for_each(add_sub_fields),
        _ => (),
    }
}
