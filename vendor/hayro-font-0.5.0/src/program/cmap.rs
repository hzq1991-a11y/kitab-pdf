//! Diagnose unsafe binary-search inputs without changing font bytes or mappings.
use rustc_hash::FxHashMap;
use skrifa::Tag;
use skrifa::raw::model::charmap::Encoding;
use skrifa::raw::tables::cmap::{Cmap, CmapSubtable, EncodingRecord};

// Each distinct subtable is scanned once, and only when a lookup actually
// consults it. Bound work even when many encoding records alias or overlap
// malicious table data. Budget exhaustion is unsafe, not an invitation to
// silently substitute another font.
const MAX_SEGMENTS: usize = 65_536;

/// The mapping class read-fonts uses to select a DMAP delta for a cmap record.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Unicode,
    AppleRoman,
    MsSymbol,
    Sjis,
    Prc,
    Big5,
    Wansung,
    Johab,
    None,
}

/// Mirrors read-fonts' `EncodingTable::read`; only the class that can receive a
/// DMAP delta matters here.
fn kind(platform: u16, encoding_id: u16) -> Kind {
    match platform {
        0 | 2 => Kind::Unicode,
        1 if encoding_id == 0 => Kind::AppleRoman,
        3 => match encoding_id {
            0 => Kind::MsSymbol,
            1 | 10 => Kind::Unicode,
            2 => Kind::Sjis,
            3 => Kind::Prc,
            4 => Kind::Big5,
            5 => Kind::Wansung,
            6 => Kind::Johab,
            _ => Kind::None,
        },
        _ => Kind::None,
    }
}

struct DmapRecord {
    platform: u16,
    encoding_id: u16,
    kind: Kind,
    ambiguous: bool,
}

pub(super) struct CmapSafety<'a> {
    cmap: Option<Cmap<'a>>,
    dmap: Option<Cmap<'a>>,
    /// Scanned on the first cmap consult, so an unused DMAP cannot spend the
    /// budget that a consulted record needs.
    dmap_records: Option<Vec<DmapRecord>>,
    checked: FxHashMap<(Tag, u32), bool>,
    remaining: usize,
}

impl<'a> CmapSafety<'a> {
    pub(super) fn new(cmap: Option<Cmap<'a>>, dmap: Option<Cmap<'a>>) -> Self {
        Self {
            cmap,
            dmap,
            dmap_records: None,
            checked: FxHashMap::default(),
            remaining: MAX_SEGMENTS,
        }
    }

    /// Whether read-fonts would select this DMAP record first for `base`.
    fn delta_applies(delta: &DmapRecord, base: EncodingRecord) -> bool {
        let (platform, encoding_id) = (base.platform_id() as u16, base.encoding_id());
        let base_kind = kind(platform, encoding_id);
        let same_ids = (delta.platform, delta.encoding_id) == (platform, encoding_id);
        if base_kind == Kind::Unicode && delta.kind == Kind::Unicode {
            return true;
        }
        same_ids || (delta.kind == base_kind && (base_kind != Kind::None || same_ids))
    }

    pub(super) fn is_ambiguous(&mut self, encoding: Encoding) -> bool {
        let Some((tag, index)) = encoding.sfnt_index() else {
            return false;
        };
        self.check_record(tag, index as usize)
    }

    fn check_record(&mut self, tag: Tag, index: usize) -> bool {
        let cmap_tag = Tag::new(b"cmap");
        let dmap_tag = Tag::new(b"DMAP");
        if tag == dmap_tag {
            self.ensure_dmap();
            return self
                .dmap_records
                .as_ref()
                .and_then(|records| records.get(index))
                .is_some_and(|record| record.ambiguous);
        }
        if tag != cmap_tag {
            return false;
        }
        let Some(table) = self.cmap.as_ref() else {
            return false;
        };
        let data = table.offset_data();
        let Some(record) = table.encoding_records().get(index).copied() else {
            return false;
        };
        // Platform/encoding IDs need not be unique. Identify the actual record's
        // offset, while reusing scans for records that share their subtable.
        let key = (tag, record.subtable_offset().to_u32());
        if let Some(&ambiguous) = self.checked.get(&key) {
            return ambiguous;
        }
        self.ensure_dmap();
        // A DMAP delta is consulted before this subtable, so an ambiguous delta
        // is as unsafe as an ambiguous base table.
        let ambiguous_delta = self
            .dmap_records
            .iter()
            .flatten()
            .filter(|delta| Self::delta_applies(delta, record))
            .any(|delta| delta.ambiguous);
        let ambiguous = ambiguous_delta || format4_is_ambiguous(&record, data, &mut self.remaining);
        self.checked.insert(key, ambiguous);
        ambiguous
    }

    fn ensure_dmap(&mut self) {
        if self.dmap_records.is_some() {
            return;
        }
        let records = self
            .dmap
            .as_ref()
            .map(|table| {
                table
                    .encoding_records()
                    .iter()
                    .filter_map(|record| {
                        let data = table.offset_data();
                        record.subtable(data).ok()?;
                        let (platform, encoding_id) =
                            (record.platform_id() as u16, record.encoding_id());
                        Some(DmapRecord {
                            platform,
                            encoding_id,
                            kind: kind(platform, encoding_id),
                            ambiguous: format4_is_ambiguous(record, data, &mut self.remaining),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.dmap_records = Some(records);
    }
}

/// Reject the unordered segment arrays that a binary search cannot resolve.
/// A well-formed table may still repeat a glyph ID; only code ownership matters.
fn format4_is_ambiguous(
    record: &EncodingRecord,
    data: skrifa::raw::FontData<'_>,
    remaining: &mut usize,
) -> bool {
    let Ok(CmapSubtable::Format4(table)) = record.subtable(data) else {
        return false;
    };
    let count = usize::from(table.seg_count_x2() / 2);
    if table.seg_count_x2() % 2 != 0 || count == 0 || count > *remaining {
        return true;
    }
    let (starts, ends) = (table.start_code(), table.end_code());
    // Truncated arrays read as empty and would otherwise look like "no
    // conflict" while the binary search silently maps every code to .notdef.
    if starts.len() < count
        || ends.len() < count
        || table.id_delta().len() < count
        || table.id_range_offsets().len() < count
    {
        return true;
    }
    *remaining -= count;
    let mut previous_end = None;
    starts.iter().zip(ends).any(|(start, end)| {
        let (start, end) = (start.get(), end.get());
        let unsafe_segment = start > end || previous_end.is_some_and(|previous| start <= previous);
        previous_end = Some(end);
        unsafe_segment
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use skrifa::raw::{FontData, FontRead};

    fn format4(segments: &[(u16, u16)]) -> Vec<u8> {
        let n = segments.len();
        let mut words = vec![4, (16 + 8 * n) as u16, 0, (2 * n) as u16, 0, 0, 0];
        words.extend(segments.iter().map(|&(_, end)| end));
        words.push(0);
        words.extend(segments.iter().map(|&(start, _)| start));
        words.extend(std::iter::repeat_n(0, 2 * n));
        words.into_iter().flat_map(u16::to_be_bytes).collect()
    }

    fn cmap(tables: &[Vec<u8>], platform: u16, encoding: u16) -> Vec<u8> {
        let mut bytes = vec![0, 0];
        bytes.extend_from_slice(&(tables.len() as u16).to_be_bytes());
        let mut offset = 4 + 8 * tables.len();
        for table in tables {
            bytes.extend_from_slice(&platform.to_be_bytes());
            bytes.extend_from_slice(&encoding.to_be_bytes());
            bytes.extend_from_slice(&(offset as u32).to_be_bytes());
            offset += table.len();
        }
        for table in tables {
            bytes.extend_from_slice(table);
        }
        bytes
    }

    fn safety(cmap: Option<&[u8]>, dmap: Option<&[u8]>) -> CmapSafety<'static> {
        // Leak test data so the borrowed-Cmap API stays exactly as in production.
        let read = |bytes: Option<&[u8]>| {
            bytes.map(|bytes| {
                let bytes: &'static [u8] = Box::leak(bytes.to_vec().into_boxed_slice());
                Cmap::read(FontData::new(bytes)).unwrap()
            })
        };
        let (cmap, dmap) = (read(cmap), read(dmap));
        CmapSafety::new(cmap, dmap)
    }

    #[test]
    fn sorted_disjoint_segments_include_zero_and_ffff_without_overflow() {
        let bytes = cmap(
            &[format4(&[(0, 0), (1, 20), (21, 65534), (65535, 65535)])],
            3,
            1,
        );
        let mut safety = safety(Some(&bytes), None);
        assert!(!safety.check_record(Tag::new(b"cmap"), 0));
    }

    #[test]
    fn duplicate_overlap_unsorted_and_reversed_segments_are_unsafe() {
        for segments in [
            vec![(65, 65), (66, 66), (66, 66), (67, 67), (65535, 65535)],
            vec![(65, 70), (68, 75), (65535, 65535)],
            vec![(66, 66), (64, 68), (48, 48), (65535, 65535)],
            vec![(66, 65), (65535, 65535)],
        ] {
            let bytes = cmap(&[format4(&segments)], 3, 1);
            let mut safety = safety(Some(&bytes), None);
            assert!(safety.check_record(Tag::new(b"cmap"), 0), "{segments:?}");
        }
    }

    #[test]
    fn truncated_segment_arrays_are_unsafe() {
        let mut table = format4(&[(65, 66), (65535, 65535)]);
        table.truncate(table.len() - 8);
        let bytes = cmap(&[table], 3, 1);
        let mut safety = safety(Some(&bytes), None);
        assert!(safety.check_record(Tag::new(b"cmap"), 0));
    }

    #[test]
    fn duplicate_encoding_ids_do_not_confuse_record_or_shared_offset_identity() {
        let mut bytes = cmap(
            &[
                format4(&[(65, 66), (65535, 65535)]),
                format4(&[(65, 66), (66, 66), (65535, 65535)]),
                format4(&[(65, 66), (65535, 65535)]),
            ],
            3,
            1,
        );
        // Third record shares the safe first subtable and is scanned only once.
        bytes.copy_within(8..12, 24);
        let mut safety = safety(Some(&bytes), None);
        let tag = Tag::new(b"cmap");
        assert!(!safety.check_record(tag, 0));
        assert!(safety.check_record(tag, 1));
        let remaining = safety.remaining;
        assert!(!safety.check_record(tag, 2));
        assert_eq!(safety.remaining, remaining);
        assert_eq!(safety.checked.len(), 2);
    }

    #[test]
    fn exhausted_scan_budget_is_unsafe_but_cached_results_stay_valid() {
        let bytes = cmap(
            &[
                format4(&[(65, 65), (65535, 65535)]),
                format4(&[(66, 66), (65535, 65535)]),
            ],
            3,
            1,
        );
        let mut safety = safety(Some(&bytes), None);
        safety.remaining = 2;
        let tag = Tag::new(b"cmap");
        assert!(!safety.check_record(tag, 0));
        assert!(safety.check_record(tag, 1));
        assert!(!safety.check_record(tag, 0));
    }

    #[test]
    fn unconsulted_records_do_not_spend_the_budget_of_the_consulted_one() {
        // One huge, well-formed record that the PDF lookup never selects must
        // not starve the small Windows (3,1) record that it does use.
        let huge = format4(&(0..4096u16).map(|i| (i * 8, i * 8 + 7)).collect::<Vec<_>>());
        let mut tables: Vec<Vec<u8>> = (0..16).map(|_| huge.clone()).collect();
        tables.push(format4(&[(65, 66), (65535, 65535)]));
        let bytes = cmap(&tables, 3, 10);
        let mut safety = safety(Some(&bytes), None);
        let tag = Tag::new(b"cmap");
        // Only the (3,1) style record is consulted; it stays safe.
        assert!(!safety.check_record(tag, 16));
        assert!(safety.remaining >= 3);
    }

    #[test]
    fn an_ambiguous_dmap_delta_makes_its_cmap_record_unsafe() {
        let good = cmap(&[format4(&[(65, 66), (65535, 65535)])], 3, 1);
        let bad_dmap = cmap(&[format4(&[(65, 66), (66, 66), (65535, 65535)])], 3, 1);
        let mut safety = safety(Some(&good), Some(&bad_dmap));
        assert!(safety.check_record(Tag::new(b"cmap"), 0));
    }

    #[test]
    fn an_unrelated_or_ordered_dmap_delta_leaves_a_valid_cmap_alone() {
        let good = cmap(&[format4(&[(65, 66), (65535, 65535)])], 3, 1);
        let ordered = cmap(&[format4(&[(65, 66), (65535, 65535)])], 3, 1);
        let mut ordered_safety = safety(Some(&good), Some(&ordered));
        assert!(!ordered_safety.check_record(Tag::new(b"cmap"), 0));
        // A Macintosh delta cannot supply a Windows (3,1) base.
        let mac = cmap(&[format4(&[(65, 66), (66, 66), (65535, 65535)])], 1, 0);
        let mut mac_safety = safety(Some(&good), Some(&mac));
        assert!(!mac_safety.check_record(Tag::new(b"cmap"), 0));
    }
}
