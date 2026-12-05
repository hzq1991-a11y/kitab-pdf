//! Length-aware BF/CID lookup coverage independent of installed fonts.
use hayro::hayro_interpret::hayro_cmap::{BfString, CMap, CMapName};

#[test]
fn bfchar_retains_all_four_source_lengths_after_numeric_conversion() {
    let cmap = CMap::parse(
        b"4 beginbfchar <01> <0041> <0001> <0042> <000001> <0043> <00000001> <0044> endbfchar",
        |_| None,
    )
    .unwrap();
    for (len, expected) in [(1, 'A'), (2, 'B'), (3, 'C'), (4, 'D')] {
        assert_eq!(
            cmap.lookup_bf_string_with_len(1, len),
            Some(BfString::Char(expected))
        );
        // PDFs sometimes use bfchar instead of cidchar for the encoding.
        assert_eq!(cmap.lookup_cid_code(1, len), Some(expected as u32));
    }
    assert_eq!(cmap.lookup_bf_string_with_len(1, 0), None);
    assert_eq!(cmap.lookup_bf_string_with_len(1, 5), None);
    assert_eq!(cmap.lookup_bf_string_with_len(2, 1), None);
    // Existing API remains available for length-insensitive callers.
    assert_eq!(cmap.lookup_bf_string(1), Some(BfString::Char('A')));
}

#[test]
fn bfrange_array_and_incremented_destinations_keep_their_source_lengths() {
    let cmap = CMap::parse(
        b"3 beginbfrange <01> <02> <0041> <0001> <0002> [<00660069> <00650301>] <000001> <000002> <0043> endbfrange",
        |_| None,
    ).unwrap();
    assert_eq!(
        cmap.lookup_bf_string_with_len(1, 1),
        Some(BfString::Char('A'))
    );
    assert_eq!(
        cmap.lookup_bf_string_with_len(2, 1),
        Some(BfString::Char('B'))
    );
    assert_eq!(
        cmap.lookup_bf_string_with_len(1, 2),
        Some(BfString::String("fi".into()))
    );
    assert_eq!(
        cmap.lookup_bf_string_with_len(2, 2),
        Some(BfString::String("e\u{301}".into()))
    );
    assert_eq!(
        cmap.lookup_bf_string_with_len(1, 3),
        Some(BfString::Char('C'))
    );
    assert_eq!(
        cmap.lookup_bf_string_with_len(2, 3),
        Some(BfString::Char('D'))
    );
    assert_eq!(cmap.lookup_bf_string_with_len(1, 4), None);
}

#[test]
fn inherited_bf_mappings_only_override_the_matching_source_length() {
    const BASE: &[u8] = b"2 beginbfchar <01> <0041> <0001> <0042> endbfchar";
    let cmap = CMap::parse(
        b"/LengthBase usecmap 1 beginbfchar <01> <0043> endbfchar",
        |name| match name {
            CMapName::Custom(b"LengthBase") => Some(BASE),
            _ => None,
        },
    )
    .unwrap();
    assert_eq!(
        cmap.lookup_bf_string_with_len(1, 1),
        Some(BfString::Char('C'))
    );
    assert_eq!(
        cmap.lookup_bf_string_with_len(1, 2),
        Some(BfString::Char('B'))
    );
    assert_eq!(cmap.lookup_cid_code(1, 1), Some('C' as u32));
    assert_eq!(cmap.lookup_cid_code(1, 2), Some('B' as u32));
    assert_eq!(cmap.lookup_bf_string_with_len(1, 3), None);
}

#[test]
fn notdef_ranges_and_cid_ranges_stay_partitioned_by_length() {
    let cmap = CMap::parse(
        b"1 begincidrange <01> <02> 10 endcidrange 1 beginnotdefrange <0001> <0002> 30 endnotdefrange",
        |_| None,
    ).unwrap();
    assert_eq!(cmap.lookup_cid_code(1, 1), Some(10));
    assert_eq!(cmap.lookup_cid_code(2, 1), Some(11));
    assert_eq!(cmap.lookup_cid_code(1, 2), Some(30));
    assert_eq!(cmap.lookup_cid_code(2, 2), Some(30));
    assert_eq!(cmap.lookup_cid_code(1, 3), None);
}

#[test]
fn bfrange_rejects_inconsistent_endpoint_lengths() {
    assert!(CMap::parse(b"1 beginbfrange <01> <0002> <0041> endbfrange", |_| None).is_none());
}
