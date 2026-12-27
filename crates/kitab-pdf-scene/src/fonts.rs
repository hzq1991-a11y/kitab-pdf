//! System substitutes for PDF fonts that do not embed their font program.
//!
//! Hayro's default fallback only contains the fourteen PDF standard fonts. CID
//! fonts need a Unicode system font: their CIDs are not glyph IDs in those small
//! Latin fonts. Hayro already handles CID -> Unicode -> substitute cmap mapping.

use fontdb::{Database, FaceInfo, ID, Source, Stretch, Style, Weight};
use hayro::hayro_interpret::font::{FallbackFontQuery, FontData, FontQuery, FontStretch};
use hayro::hayro_interpret::hayro_cmap::CidFamily;
use hayro::hayro_interpret::{FontResolverFn, InterpreterSettings};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

static RESOLVER: LazyLock<FontResolverFn> = LazyLock::new(|| Arc::new(resolve_font));
/// One shared resolver identity per process: a fresh `Arc` per page would defeat
/// the parsed-font cache's resolver-identity component and re-parse every font.
static CMAP_RESOLVER: LazyLock<hayro::hayro_interpret::CMapResolverFn> =
    LazyLock::new(|| Arc::new(hayro::hayro_interpret::hayro_cmap::load_embedded));
static SYSTEM_FONTS: LazyLock<SystemFonts> = LazyLock::new(SystemFonts::new);

type ResolvedFont = (FontData, u32);

/// Keep drawing and text extraction on the same font and CMap policy.
pub(crate) fn interpreter_settings() -> InterpreterSettings {
    InterpreterSettings {
        font_resolver: RESOLVER.clone(),
        cmap_resolver: CMAP_RESOLVER.clone(),
        ..InterpreterSettings::default()
    }
}

fn resolve_font(query: &FontQuery) -> Option<ResolvedFont> {
    match query {
        // Preserve the existing metrics and embedded standard-font programs.
        FontQuery::Standard(font) => Some(font.get_font_data()),
        FontQuery::Fallback(query) => SYSTEM_FONTS
            .resolve(query)
            .or_else(|| Some(query.pick_standard_font().get_font_data())),
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Script {
    Unknown,
    SimplifiedChinese,
    TraditionalChinese,
    Japanese,
    Korean,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Request {
    names: Vec<String>,
    script: Script,
    serif: bool,
    stretch: Stretch,
    weight: Weight,
    style: Style,
    required_unicode: Option<char>,
}

impl Request {
    fn new(query: &FallbackFontQuery) -> Self {
        let mut names = Vec::new();
        for name in [
            query.post_script_name.as_deref(),
            query.font_name.as_deref(),
            query.font_family.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let name = normalize_name(name);
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
        let has_name = |parts: &[&str]| {
            names
                .iter()
                .any(|name| parts.iter().any(|part| name.contains(part)))
        };
        let script = match query.character_collection.as_ref().map(|cc| &cc.family) {
            Some(CidFamily::AdobeGB1) => Script::SimplifiedChinese,
            Some(CidFamily::AdobeCNS1) => Script::TraditionalChinese,
            Some(CidFamily::AdobeJapan1) => Script::Japanese,
            Some(CidFamily::AdobeKorea1) => Script::Korean,
            _ if has_name(&["heisei", "kozuka", "mincho", "gothicbbb", "ryumin"]) => {
                Script::Japanese
            }
            _ if has_name(&["myeongjo", "batang", "dotum", "gulim", "hysm", "hygothic"]) => {
                Script::Korean
            }
            _ if has_name(&["msung", "mingliu", "jhenghei", "mhei"]) => Script::TraditionalChinese,
            _ if has_name(&["stsong", "sthei", "simsun", "simhei", "yahei", "fangsong"]) => {
                Script::SimplifiedChinese
            }
            _ => Script::Unknown,
        };
        let serif = query.is_serif
            || has_name(&[
                "song", "sung", "simsun", "ming", "mincho", "ryumin", "batang", "myeongjo",
            ]);
        let weight = if query.is_bold || has_name(&["bold"]) {
            query.font_weight.max(700)
        } else {
            query.font_weight
        };
        let style = if query.is_italic || has_name(&["italic", "oblique"]) {
            Style::Italic
        } else {
            Style::Normal
        };
        Self {
            names,
            script,
            serif,
            stretch: match query.font_stretch {
                FontStretch::UltraCondensed => Stretch::UltraCondensed,
                FontStretch::ExtraCondensed => Stretch::ExtraCondensed,
                FontStretch::Condensed => Stretch::Condensed,
                FontStretch::SemiCondensed => Stretch::SemiCondensed,
                FontStretch::Normal => Stretch::Normal,
                FontStretch::SemiExpanded => Stretch::SemiExpanded,
                FontStretch::Expanded => Stretch::Expanded,
                FontStretch::ExtraExpanded => Stretch::ExtraExpanded,
                FontStretch::UltraExpanded => Stretch::UltraExpanded,
            },
            weight: Weight(weight.clamp(100, 900) as u16),
            style,
            required_unicode: query.required_unicode,
        }
    }

    fn families(&self) -> &'static [&'static str] {
        match (self.script, self.serif) {
            (Script::SimplifiedChinese, true) => &[
                "SimSun",
                "NSimSun",
                "Noto Serif CJK SC",
                "Source Han Serif SC",
                "Songti SC",
                "STSong",
                "Microsoft YaHei",
                "SimHei",
                "Noto Sans CJK SC",
            ],
            (Script::SimplifiedChinese, false) => &[
                "Microsoft YaHei",
                "SimHei",
                "DengXian",
                "Noto Sans CJK SC",
                "Source Han Sans SC",
                "PingFang SC",
                "WenQuanYi Zen Hei",
                "SimSun",
            ],
            (Script::TraditionalChinese, true) => &[
                "MingLiU",
                "PMingLiU",
                "Noto Serif CJK TC",
                "Source Han Serif TC",
                "Songti TC",
                "Microsoft JhengHei",
                "Noto Sans CJK TC",
                "Microsoft YaHei",
            ],
            (Script::TraditionalChinese, false) => &[
                "Microsoft JhengHei",
                "Noto Sans CJK TC",
                "Source Han Sans TC",
                "PingFang TC",
                "MingLiU",
                "PMingLiU",
                "Microsoft YaHei",
            ],
            (Script::Japanese, true) => &[
                "Yu Mincho",
                "MS Mincho",
                "Noto Serif CJK JP",
                "Source Han Serif",
                "Hiragino Mincho ProN",
                "Yu Gothic",
                "MS Gothic",
                "Meiryo",
                "Noto Sans CJK JP",
            ],
            (Script::Japanese, false) => &[
                "Yu Gothic",
                "MS Gothic",
                "Meiryo",
                "Noto Sans CJK JP",
                "Source Han Sans",
                "Hiragino Sans",
                "Hiragino Kaku Gothic ProN",
                "Noto Serif CJK JP",
            ],
            (Script::Korean, true) => &[
                "Batang",
                "Noto Serif CJK KR",
                "Source Han Serif K",
                "AppleMyungjo",
                "Malgun Gothic",
                "Gulim",
                "Noto Sans CJK KR",
            ],
            (Script::Korean, false) => &[
                "Malgun Gothic",
                "Gulim",
                "Dotum",
                "Noto Sans CJK KR",
                "Source Han Sans K",
                "Apple SD Gothic Neo",
                "Batang",
            ],
            // Identity/unknown collections often still have a ToUnicode map.
            // Prefer a broad Unicode substitute over a Latin-only standard font.
            (Script::Unknown, _) => &[
                "Arial Unicode MS",
                "Microsoft YaHei",
                "Microsoft JhengHei",
                "Noto Sans CJK SC",
                "Source Han Sans SC",
                "PingFang SC",
                "WenQuanYi Zen Hei",
                "SimSun",
                "Yu Gothic",
                "MS Gothic",
                "Malgun Gothic",
                "Gulim",
                "Noto Sans CJK JP",
                "Noto Sans CJK TC",
                "Noto Sans CJK KR",
            ],
        }
    }

    fn required_character(&self) -> Option<char> {
        if let Some(character) = self.required_unicode {
            return Some(character);
        }
        match self.script {
            Script::SimplifiedChinese | Script::TraditionalChinese => Some('中'),
            Script::Japanese => Some('あ'),
            Script::Korean => Some('한'),
            Script::Unknown => None,
        }
    }
}

fn normalize_name(name: &str) -> String {
    let name = name.trim_start_matches('@');
    let name = if name.as_bytes().get(6) == Some(&b'+')
        && name.as_bytes()[..6].iter().all(u8::is_ascii_uppercase)
    {
        &name[7..]
    } else {
        name
    };
    name.trim_start_matches('@')
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '-' | '_' | ','))
        .flat_map(char::to_lowercase)
        .collect()
}

#[derive(Default)]
struct FontCache {
    requests: HashMap<Request, Option<ResolvedFont>>,
    // Several TTC faces share a file; keep a single owned copy of its bytes.
    files: HashMap<PathBuf, Option<FontData>>,
}

struct SystemFonts {
    database: Database,
    names: HashMap<String, Vec<ID>>,
    cache: Mutex<FontCache>,
}

impl SystemFonts {
    fn new() -> Self {
        let mut database = Database::new();
        // No scan for embedded or standard fonts, and at most one scan per process.
        database.load_system_fonts();
        Self::from_database(database)
    }

    fn from_database(database: Database) -> Self {
        let mut names: HashMap<String, Vec<ID>> = HashMap::new();
        for face in database.faces() {
            for name in std::iter::once(face.post_script_name.as_str())
                .chain(face.families.iter().map(|family| family.0.as_str()))
            {
                let ids = names.entry(normalize_name(name)).or_default();
                if !ids.contains(&face.id) {
                    ids.push(face.id);
                }
            }
        }
        Self {
            database,
            names,
            cache: Mutex::new(FontCache::default()),
        }
    }

    fn resolve(&self, query: &FallbackFontQuery) -> Option<ResolvedFont> {
        let request = Request::new(query);
        let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(resolved) = cache.requests.get(&request) {
            return resolved.clone();
        }
        let mut resolved = None;
        let mut visited = Vec::new();
        for name in request
            .names
            .iter()
            .cloned()
            .chain(request.families().iter().map(|name| normalize_name(name)))
        {
            for id in self.matching_faces(&name, &request) {
                if visited.contains(&id) {
                    continue;
                }
                visited.push(id);
                // Check coverage before retaining owned bytes. A rare character
                // may require probing many faces; rejected files must not stay in
                // the process-wide byte cache.
                if self.supports(id, &request) {
                    resolved = self.load_face(id, &mut cache);
                    if resolved.is_some() {
                        break;
                    }
                }
            }
            if resolved.is_some() {
                break;
            }
        }
        if resolved.is_none() && request.required_unicode.is_some() {
            // A named family or a collection representative cannot guarantee
            // coverage of supplementary Han, symbols or another script in the
            // same PDF font. Search installed faces only for an actual missing
            // character, keeping the normal family choice stable.
            let mut faces = self.database.faces().collect::<Vec<_>>();
            faces.sort_by_key(|face| face_score(face, "", &request));
            for face in faces {
                if !visited.contains(&face.id) && self.supports(face.id, &request) {
                    resolved = self.load_face(face.id, &mut cache);
                    if resolved.is_some() {
                        break;
                    }
                }
            }
        }
        cache.requests.insert(request, resolved.clone());
        resolved
    }

    fn supports(&self, id: ID, request: &Request) -> bool {
        self.database
            .with_face_data(id, |data, index| {
                ttf_parser::Face::parse(data, index)
                    .ok()
                    .is_some_and(|face| {
                        request.required_character().is_none_or(|character| {
                            face.glyph_index(character)
                                .is_some_and(|glyph| glyph.0 != 0)
                        })
                    })
            })
            .unwrap_or(false)
    }

    fn matching_faces(&self, name: &str, request: &Request) -> Vec<ID> {
        let mut faces = self
            .names
            .get(name)
            .into_iter()
            .flatten()
            .filter_map(|id| self.database.face(*id))
            .collect::<Vec<_>>();
        faces.sort_by_key(|face| face_score(face, name, request));
        faces.into_iter().map(|face| face.id).collect()
    }

    fn load_face(&self, id: ID, cache: &mut FontCache) -> Option<ResolvedFont> {
        let (source, index) = self.database.face_source(id)?;
        let data = match source {
            Source::Binary(data) => data,
            Source::File(path) => cache
                .files
                .entry(path.clone())
                .or_insert_with(|| {
                    std::fs::read(path)
                        .ok()
                        .map(|bytes| Arc::new(bytes) as FontData)
                })
                .clone()?,
            // This database does not request persistent memory mappings, but keep
            // returned data owned even if that source type is used in the future.
            Source::SharedFile(path, data) => cache
                .files
                .entry(path)
                .or_insert_with(|| Some(Arc::new(data.as_ref().as_ref().to_vec()) as FontData))
                .clone()?,
        };
        Some((data, index))
    }
}

fn face_score(face: &FaceInfo, name: &str, request: &Request) -> (bool, u16, bool, u16) {
    (
        normalize_name(&face.post_script_name) != name,
        face.stretch
            .to_number()
            .abs_diff(request.stretch.to_number()),
        face.style != request.style,
        face.weight.0.abs_diff(request.weight.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_collection_select_the_requested_script() {
        let mut query = FallbackFontQuery {
            post_script_name: Some("ABCDEF+@SimSun,Bold".into()),
            ..FallbackFontQuery::default()
        };
        let request = Request::new(&query);
        assert_eq!(request.script, Script::SimplifiedChinese);
        assert!(request.serif);
        assert_eq!(request.weight, Weight::BOLD);
        query.character_collection =
            Some(hayro::hayro_interpret::hayro_cmap::CharacterCollection {
                family: CidFamily::AdobeCNS1,
                supplement: 0,
            });
        assert_eq!(Request::new(&query).script, Script::TraditionalChinese);
    }

    #[test]
    fn standard_fonts_keep_the_original_embedded_program() {
        let font = hayro::hayro_interpret::font::StandardFont::Helvetica;
        let (expected, expected_index) = font.get_font_data();
        let (actual, actual_index) = resolve_font(&FontQuery::Standard(font)).unwrap();
        assert_eq!(actual_index, expected_index);
        assert_eq!(actual.as_ref().as_ref(), expected.as_ref().as_ref());
    }

    #[test]
    fn unavailable_system_fonts_return_no_match_without_panicking() {
        let fonts = SystemFonts::from_database(Database::new());
        let query = FallbackFontQuery {
            post_script_name: Some("UninstalledBookFont".into()),
            ..FallbackFontQuery::default()
        };
        assert!(fonts.resolve(&query).is_none());
        assert!(
            fonts.resolve(&query).is_none(),
            "cache an unavailable font safely"
        );
    }

    // Minimal sfnt with one format-12 mapping. No installed fonts are needed
    // to test coverage policy; fontdb metadata is deliberately injected below.
    fn coverage_font(character: char) -> FontData {
        let mut cmap = vec![0_u8; 40];
        cmap[2..4].copy_from_slice(&1_u16.to_be_bytes());
        cmap[4..6].copy_from_slice(&3_u16.to_be_bytes());
        cmap[6..8].copy_from_slice(&10_u16.to_be_bytes());
        cmap[8..12].copy_from_slice(&12_u32.to_be_bytes());
        cmap[12..14].copy_from_slice(&12_u16.to_be_bytes());
        cmap[16..20].copy_from_slice(&28_u32.to_be_bytes());
        cmap[24..28].copy_from_slice(&1_u32.to_be_bytes());
        cmap[28..32].copy_from_slice(&(character as u32).to_be_bytes());
        cmap[32..36].copy_from_slice(&(character as u32).to_be_bytes());
        cmap[36..40].copy_from_slice(&1_u32.to_be_bytes());
        let mut head = vec![0_u8; 54];
        head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
        let mut hhea = vec![0_u8; 36];
        hhea[34..36].copy_from_slice(&2_u16.to_be_bytes());
        let mut maxp = vec![0_u8; 6];
        maxp[..4].copy_from_slice(&0x0000_5000_u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&2_u16.to_be_bytes());
        let tables = [
            (*b"cmap", cmap),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"maxp", maxp),
        ];
        let mut data = vec![0_u8; 12 + tables.len() * 16];
        data[..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        data[4..6].copy_from_slice(&(tables.len() as u16).to_be_bytes());
        for (index, (tag, table)) in tables.into_iter().enumerate() {
            let record = 12 + index * 16;
            let offset = data.len() as u32;
            data[record..record + 4].copy_from_slice(&tag);
            data[record + 8..record + 12].copy_from_slice(&offset.to_be_bytes());
            data[record + 12..record + 16].copy_from_slice(&(table.len() as u32).to_be_bytes());
            data.extend_from_slice(&table);
        }
        Arc::new(data)
    }

    fn add_face(database: &mut Database, name: &str, character: char) {
        database.push_face_info(FaceInfo {
            id: ID::dummy(),
            source: Source::Binary(coverage_font(character)),
            index: 0,
            families: vec![(name.into(), fontdb::Language::English_UnitedStates)],
            post_script_name: name.into(),
            style: Style::Normal,
            weight: Weight::NORMAL,
            stretch: Stretch::Normal,
            monospaced: false,
        });
    }

    #[test]
    fn character_coverage_searches_unnamed_faces_and_caches_by_unicode() {
        let mut database = Database::new();
        add_face(&mut database, "Preferred", 'A');
        add_face(&mut database, "UnlistedSupplement", '\u{20000}');
        let fonts = SystemFonts::from_database(database);
        let mut query = FallbackFontQuery {
            post_script_name: Some("Preferred".into()),
            ..FallbackFontQuery::default()
        };
        let (ordinary, _) = fonts.resolve(&query).expect("named family");
        query.required_unicode = Some('\u{20000}');
        let (supplement, index) = fonts
            .resolve(&query)
            .expect("supplementary Han in unlisted family");
        assert!(!Arc::ptr_eq(&ordinary, &supplement));
        assert_eq!(
            ttf_parser::Face::parse(supplement.as_ref().as_ref(), index)
                .unwrap()
                .glyph_index('\u{20000}'),
            Some(ttf_parser::GlyphId(1))
        );
        let (again, _) = fonts.resolve(&query).unwrap();
        assert!(Arc::ptr_eq(&again, &supplement));
        query.required_unicode = Some('Z');
        assert!(
            fonts.resolve(&query).is_none(),
            "missing coverage is not a family-name match"
        );
        query.required_unicode = Some('A');
        assert!(Arc::ptr_eq(&fonts.resolve(&query).unwrap().0, &ordinary));
    }

    #[test]
    fn collection_representative_does_not_override_an_actual_character() {
        let mut database = Database::new();
        add_face(&mut database, "Preferred", 'A');
        let fonts = SystemFonts::from_database(database);
        let mut query = FallbackFontQuery {
            post_script_name: Some("Preferred".into()),
            character_collection: Some(hayro::hayro_interpret::hayro_cmap::CharacterCollection {
                family: CidFamily::AdobeGB1,
                supplement: 0,
            }),
            ..FallbackFontQuery::default()
        };
        assert!(
            fonts.resolve(&query).is_none(),
            "initial collection requires its representative"
        );
        query.required_unicode = Some('A');
        assert!(
            fonts.resolve(&query).is_some(),
            "a real Latin character may use a Latin font"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_ttc_substitute_keeps_its_nonzero_face_index_and_shared_data() {
        let fonts = &*SYSTEM_FONTS;
        let face = fonts
            .database
            .faces()
            .find(|face| face.index > 0 && face.families.iter().any(|family| family.0 == "NSimSun"))
            .expect("Windows CJK regression requires the NSimSun face from simsun.ttc");
        let query = FallbackFontQuery {
            post_script_name: Some(face.post_script_name.clone()),
            ..FallbackFontQuery::default()
        };
        let (first, index) = fonts.resolve(&query).expect("resolve TTC substitute");
        let (second, repeated_index) = fonts.resolve(&query).expect("resolve cached substitute");
        assert_eq!(index, face.index);
        assert_eq!(repeated_index, index);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(
            ttf_parser::Face::parse(first.as_ref().as_ref(), index)
                .unwrap()
                .glyph_index('中')
                .is_some_and(|glyph| glyph.0 != 0)
        );
    }
}
