//! Language code normalization (ISO 639-2/T) and filename ↔ header cross-check.
//!
//! Combines tinyMediaManager's `LanguageUtils.parseLanguageFromString` with
//! Spanish release tag detection (`Castellano`, `Latino`, `Esp`, `Ing`, `Ale`...)
//! and title-aware stripping so words inside movie/show titles ("El inglés...")
//! never cause false audio language detections.

use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

/// `639-1|639-2/T|639-2/B|English|Spanish|native`.
const TABLE: &str = "\
aa|aar|aar|Afar|afar|Afaraf
ab|abk|abk|Abkhazian|abjasio|аҧсуа
ae|ave|ave|Avestan|avéstico|avesta
af|afr|afr|Afrikaans|afrikáans|Afrikaans
ak|aka|aka|Akan|akan|Akan
am|amh|amh|Amharic|amárico|አማርኛ
an|arg|arg|Aragonese|aragonés|aragonés
ar|ara|ara|Arabic|árabe|العربية
as|asm|asm|Assamese|asamés|অসমীয়া
av|ava|ava|Avaric|avar|авар
ay|aym|aym|Aymara|aimara|aymar
az|aze|aze|Azerbaijani|azerbaiyano|azərbaycan
ba|bak|bak|Bashkir|baskir|башҡорт
be|bel|bel|Belarusian|bielorruso|беларуская
bg|bul|bul|Bulgarian|búlgaro|български
bh|bih|bih|Bihari|bihari|भोजपुरी
bi|bis|bis|Bislama|bislama|Bislama
bm|bam|bam|Bambara|bambara|bamanakan
bn|ben|ben|Bengali|bengalí|বাংলা
bo|bod|tib|Tibetan|tibetano|བོད་སྐད་
br|bre|bre|Breton|bretón|brezhoneg
bs|bos|bos|Bosnian|bosnio|bosanski
ca|cat|cat|Catalan|catalán|català
ce|che|che|Chechen|checheno|нохчийн
ch|cha|cha|Chamorro|chamorro|Chamoru
co|cos|cos|Corsican|corso|corsu
cr|cre|cre|Cree|cree|ᓀᐦᐃᔭᐍᐏᐣ
cs|ces|cze|Czech|checo|čeština
cu|chu|chu|Church Slavic|eslavo eclesiástico|ѩзыкъ словѣньскъ
cv|chv|chv|Chuvash|chuvasio|чӑваш
cy|cym|wel|Welsh|galés|Cymraeg
da|dan|dan|Danish|danés|dansk
de|deu|ger|German|alemán|Deutsch
dv|div|div|Divehi|divehi|ދިވެހި
dz|dzo|dzo|Dzongkha|dzongkha|རྫོང་ཁ
ee|ewe|ewe|Ewe|ewé|Eʋegbe
el|ell|gre|Greek|griego|Ελληνικά
en|eng|eng|English|inglés|English
eo|epo|epo|Esperanto|esperanto|esperanto
es|spa|spa|Spanish|español|español
et|est|est|Estonian|estonio|eesti
eu|eus|baq|Basque|euskera|euskara
fa|fas|per|Persian|persa|فارسی
ff|ful|ful|Fulah|fula|Pulaar
fi|fin|fin|Finnish|finés|suomi
fj|fij|fij|Fijian|fiyiano|vosa Vakaviti
fo|fao|fao|Faroese|feroés|føroyskt
fr|fra|fre|French|francés|français
fy|fry|fry|Western Frisian|frisón occidental|Frysk
ga|gle|gle|Irish|irlandés|Gaeilge
gd|gla|gla|Scottish Gaelic|gaélico escocés|Gàidhlig
gl|glg|glg|Galician|gallego|galego
gn|grn|grn|Guarani|guaraní|avañe'ẽ
gu|guj|guj|Gujarati|guyaratí|ગુજરાતી
gv|glv|glv|Manx|manés|Gaelg
ha|hau|hau|Hausa|hausa|Hausa
he|heb|heb|Hebrew|hebreo|עברית
hi|hin|hin|Hindi|hindi|हिन्दी
ho|hmo|hmo|Hiri Motu|hiri motu|Hiri Motu
hr|hrv|hrv|Croatian|croata|hrvatski
ht|hat|hat|Haitian|criollo haitiano|Kreyòl ayisyen
hu|hun|hun|Hungarian|húngaro|magyar
hy|hye|arm|Armenian|armenio|հայերեն
hz|her|her|Herero|herero|Otjiherero
ia|ina|ina|Interlingua|interlingua|interlingua
id|ind|ind|Indonesian|indonesio|Indonesia
ie|ile|ile|Interlingue|interlingue|Interlingue
ig|ibo|ibo|Igbo|igbo|Igbo
ii|iii|iii|Sichuan Yi|yi de Sichuán|ꆈꌠꉙ
ik|ipk|ipk|Inupiaq|inupiaq|Iñupiaq
io|ido|ido|Ido|ido|Ido
is|isl|ice|Icelandic|islandés|íslenska
it|ita|ita|Italian|italiano|italiano
iu|iku|iku|Inuktitut|inuktitut|ᐃᓄᒃᑎᑐᑦ
ja|jpn|jpn|Japanese|japonés|日本語
jv|jav|jav|Javanese|javanés|Jawa
ka|kat|geo|Georgian|georgiano|ქართული
kg|kon|kon|Kongo|kongo|Kikongo
ki|kik|kik|Kikuyu|kikuyu|Gikuyu
kj|kua|kua|Kuanyama|kuanyama|Kuanyama
kk|kaz|kaz|Kazakh|kazajo|қазақ тілі
kl|kal|kal|Kalaallisut|groenlandés|kalaallisut
km|khm|khm|Khmer|jemer|ខ្មែរ
kn|kan|kan|Kannada|canarés|ಕನ್ನಡ
ko|kor|kor|Korean|coreano|한국어
kr|kau|kau|Kanuri|kanuri|Kanuri
ks|kas|kas|Kashmiri|cachemir|کٲشُر
ku|kur|kur|Kurdish|kurdo|kurdî
kv|kom|kom|Komi|komi|коми
kw|cor|cor|Cornish|córnico|kernewek
ky|kir|kir|Kyrgyz|kirguís|кыргызча
la|lat|lat|Latin|latín|latine
lb|ltz|ltz|Luxembourgish|luxemburgués|Lëtzebuergesch
lg|lug|lug|Ganda|ganda|Luganda
li|lim|lim|Limburgish|limburgués|Limburgs
ln|lin|lin|Lingala|lingala|lingála
lo|lao|lao|Lao|lao|ລາວ
lt|lit|lit|Lithuanian|lituano|lietuvių
lu|lub|lub|Luba-Katanga|luba-katanga|Tshiluba
lv|lav|lav|Latvian|letón|latviešu
mg|mlg|mlg|Malagasy|malgache|Malagasy
mh|mah|mah|Marshallese|marshalés|Kajin M̧ajeļ
mi|mri|mao|Maori|maorí|Māori
mk|mkd|mac|Macedonian|macedonio|македонски
ml|mal|mal|Malayalam|malayálam|മലയാളം
mn|mon|mon|Mongolian|mongol|монгол
mr|mar|mar|Marathi|maratí|मराठी
ms|msa|may|Malay|malayo|Melayu
mt|mlt|mlt|Maltese|maltés|Malti
my|mya|bur|Burmese|birmano|မြန်မာ
na|nau|nau|Nauru|nauruano|Dorerin Naoero
nb|nob|nob|Norwegian Bokmål|noruego bokmal|norsk bokmål
nd|nde|nde|North Ndebele|ndebele septentrional|isiNdebele
ne|nep|nep|Nepali|nepalí|नेपाली
ng|ndo|ndo|Ndonga|ndonga|Owambo
nl|nld|dut|Dutch|neerlandés|Nederlands
nn|nno|nno|Norwegian Nynorsk|noruego nynorsk|norsk nynorsk
no|nor|nor|Norwegian|noruego|norsk
nr|nbl|nbl|South Ndebele|ndebele meridional|isiNdebele
nv|nav|nav|Navajo|navajo|Diné bizaad
ny|nya|nya|Nyanja|nyanja|chiCheŵa
oc|oci|oci|Occitan|occitano|occitan
oj|oji|oji|Ojibwa|ojibwa|ᐊᓂᔑᓈᐯᒧᐎᓐ
om|orm|orm|Oromo|oromo|Oromoo
or|ori|ori|Odia|oriya|ଓଡ଼ିଆ
os|oss|oss|Ossetic|osético|ирон
pa|pan|pan|Punjabi|panyabí|ਪੰਜਾਬੀ
pi|pli|pli|Pali|pali|पाऴि
pl|pol|pol|Polish|polaco|polski
ps|pus|pus|Pashto|pastún|پښتو
pt|por|por|Portuguese|portugués|português
qu|que|que|Quechua|quechua|Runasimi
rm|roh|roh|Romansh|romanche|rumantsch
rn|run|run|Rundi|kirundi|Ikirundi
ro|ron|rum|Romanian|rumano|română
ru|rus|rus|Russian|ruso|русский
rw|kin|kin|Kinyarwanda|kinyarwanda|Kinyarwanda
sa|san|san|Sanskrit|sánscrito|संस्कृत भाषा
sc|srd|srd|Sardinian|sardo|sardu
sd|snd|snd|Sindhi|sindi|سنڌي
se|sme|sme|Northern Sami|sami septentrional|davvisámegiella
sg|sag|sag|Sango|sango|Sängö
si|sin|sin|Sinhala|cingalés|සිංහල
sk|slk|slo|Slovak|eslovaco|slovenčina
sl|slv|slv|Slovenian|esloveno|slovenščina
sm|smo|smo|Samoan|samoano|Gagana Samoa
sn|sna|sna|Shona|shona|chiShona
so|som|som|Somali|somalí|Soomaali
sq|sqi|alb|Albanian|albanés|shqip
sr|srp|srp|Serbian|serbio|српски
ss|ssw|ssw|Swati|suazi|SiSwati
st|sot|sot|Southern Sotho|sotho meridional|Sesotho
su|sun|sun|Sundanese|sundanés|Basa Sunda
sv|swe|swe|Swedish|sueco|svenska
sw|swa|swa|Swahili|suajili|Kiswahili
ta|tam|tam|Tamil|tamil|தமிழ்
te|tel|tel|Telugu|telugu|తెలుగు
tg|tgk|tgk|Tajik|tayiko|тоҷикӣ
th|tha|tha|Thai|tailandés|ไทย
ti|tir|tir|Tigrinya|tigriña|ትግርኛ
tk|tuk|tuk|Turkmen|turcomano|türkmen dili
tl|tgl|tgl|Tagalog|tagalo|Tagalog
tn|tsn|tsn|Tswana|setsuana|Setswana
to|ton|ton|Tongan|tongano|lea fakatonga
tr|tur|tur|Turkish|turco|Türkçe
ts|tso|tso|Tsonga|tsonga|Xitsonga
tt|tat|tat|Tatar|tártaro|татар
tw|twi|twi|Twi|twi|Twi
ty|tah|tah|Tahitian|tahitiano|Reo Tahiti
ug|uig|uig|Uyghur|uigur|ئۇيغۇرچە
uk|ukr|ukr|Ukrainian|ucraniano|українська
ur|urd|urd|Urdu|urdu|اردو
uz|uzb|uzb|Uzbek|uzbeko|o‘zbek
ve|ven|ven|Venda|venda|Tshivenḓa
vi|vie|vie|Vietnamese|vietnamita|Tiếng Việt
vo|vol|vol|Volapük|volapük|Volapük
wa|wln|wln|Walloon|valón|walon
wo|wol|wol|Wolof|wólof|Wolof
xh|xho|xho|Xhosa|xhosa|isiXhosa
yi|yid|yid|Yiddish|yidis|ייִדיש
yo|yor|yor|Yoruba|yoruba|Èdè Yorùbá
za|zha|zha|Zhuang|zhuang|Saɯ cueŋƅ
zh|zho|chi|Chinese|chino|中文
zu|zul|zul|Zulu|zulú|isiZulu";

static PART_ROMAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Part [Ii]+").expect("regex"));

/// Lower-cased key → ISO 639-2/T code.
static KEYS: LazyLock<HashMap<String, &'static str>> = LazyLock::new(|| {
    let mut iso: HashMap<String, &'static str> = HashMap::new();
    let mut names: Vec<(String, &'static str)> = Vec::new();
    for line in TABLE.lines() {
        let f: Vec<&'static str> = line.split('|').collect();
        let (one, t, b, en, es, native) = (f[0], f[1], f[2], f[3], f[4], f[5]);
        iso.insert(t.to_string(), t);
        iso.insert(b.to_string(), t);
        iso.insert(one.to_string(), t);
        names.push((en.to_lowercase(), t));
        names.push((es.to_lowercase(), t));
        names.push((native.to_lowercase(), t));
        if en.chars().count() >= 3 {
            names.push((en.chars().take(3).collect::<String>().to_lowercase(), t));
        }
    }
    // Common release tags & Spanish aliases
    for (k, t) in [
        ("castellano", "spa"),
        ("cast", "spa"),
        ("esp", "spa"),
        ("latino", "spa"),
        ("deutsch", "deu"),
        ("francais", "fra"),
        ("japones", "jpn"),
        ("ingles", "eng"),
        ("ing", "eng"),
        ("espanol", "spa"),
        ("frances", "fra"),
        ("aleman", "deu"),
        ("ale", "deu"),
        ("portugues", "por"),
        ("catala", "cat"),
        ("catalan", "cat"),
        ("euskera", "eus"),
        ("gallego", "glg"),
        ("gal", "glg"),
    ] {
        names.push((k.to_string(), t));
    }
    let mut map = iso;
    for (k, t) in names {
        map.entry(k).or_insert(t);
    }
    map.insert("zxx".into(), "zxx");
    map.insert("pob".into(), "pob");
    map.insert("pt-br".into(), "pob");
    map
});

/// ISO 639-1 → 639-2/T, for `ll-RR` language tags.
static TWO_LETTER: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    TABLE
        .lines()
        .map(|l| {
            let mut f = l.split('|');
            (f.next().unwrap_or(""), f.next().unwrap_or(""))
        })
        .collect()
});

fn lookup(key: &str) -> Option<&'static str> {
    if let Some(t) = KEYS.get(key) {
        return Some(t);
    }
    let (lang, region) = key.split_once('-')?;
    let valid_region = (region.len() == 2 && region.chars().all(|c| c.is_ascii_alphabetic()))
        || (region.len() == 3 && region.chars().all(|c| c.is_ascii_digit()))
        || (region.len() == 4 && region.chars().all(|c| c.is_ascii_alphabetic()));
    if valid_region {
        TWO_LETTER.get(lang).copied()
    } else {
        None
    }
}

fn is_delimiter(c: char) -> bool {
    matches!(c, ' ' | '_' | '.' | '-')
}

/// `LanguageUtils.parseLanguageFromString`: ISO 639-2/T code or "".
pub fn parse_language_from_string(input: &str) -> String {
    if input.trim().is_empty() {
        return String::new();
    }
    let s = PART_ROMAN_RE.replace_all(input, "");
    let s = s
        .split('/')
        .find(|p| !p.is_empty())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if s.is_empty() {
        return String::new();
    }
    let mut candidates: Vec<&str> = vec![s.as_str()];
    for (i, c) in s.char_indices() {
        if is_delimiter(c) {
            let rest = &s[i + c.len_utf8()..];
            if !rest.is_empty() && !rest.starts_with(is_delimiter) {
                candidates.push(rest);
            }
        }
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.len()));
    for c in candidates {
        if let Some(t) = lookup(c) {
            return t.to_string();
        }
    }
    String::new()
}

/// Language tokens safe to detect anywhere inside the technical tail of a
/// release filename (avoids ambiguous 2-letter words like `in`, `de`, `la`, `it`, `no`, `is`).
const FILENAME_LANG_TOKENS: &[(&str, &str)] = &[
    ("castellano", "spa"),
    ("cast", "spa"),
    ("espanol", "spa"),
    ("español", "spa"),
    ("spanish", "spa"),
    ("esp", "spa"),
    ("spa", "spa"),
    ("latino", "lat"),
    ("lat", "lat"),
    ("english", "eng"),
    ("ingles", "eng"),
    ("inglés", "eng"),
    ("eng", "eng"),
    ("ing", "eng"),
    ("french", "fra"),
    ("frances", "fra"),
    ("francés", "fra"),
    ("fra", "fra"),
    ("fre", "fra"),
    ("german", "deu"),
    ("aleman", "deu"),
    ("alemán", "deu"),
    ("deutsch", "deu"),
    ("deu", "deu"),
    ("ger", "deu"),
    ("italian", "ita"),
    ("italiano", "ita"),
    ("ita", "ita"),
    ("japanese", "jpn"),
    ("japones", "jpn"),
    ("japonés", "jpn"),
    ("jpn", "jpn"),
    ("jap", "jpn"),
    ("korean", "kor"),
    ("coreano", "kor"),
    ("kor", "kor"),
    ("portuguese", "por"),
    ("portugues", "por"),
    ("portugués", "por"),
    ("por", "por"),
    ("catalan", "cat"),
    ("catalán", "cat"),
    ("catala", "cat"),
    ("cat", "cat"),
    ("euskera", "eus"),
    ("eus", "eus"),
    ("gallego", "glg"),
    ("glg", "glg"),
    ("russian", "rus"),
    ("ruso", "rus"),
    ("rus", "rus"),
    ("chinese", "zho"),
    ("chino", "zho"),
    ("zho", "zho"),
    ("chi", "zho"),
    ("valenciano", "cat"),
    ("val", "cat"),
    ("hungarian", "hun"),
    ("hungaro", "hun"),
    ("hun", "hun"),
    ("polish", "pol"),
    ("polaco", "pol"),
    ("pol", "pol"),
    ("czech", "ces"),
    ("checo", "ces"),
    ("ces", "ces"),
    ("cze", "ces"),
    ("slovak", "slk"),
    ("eslovaco", "slk"),
    ("slk", "slk"),
    ("slo", "slk"),
    ("romanian", "ron"),
    ("rumano", "ron"),
    ("ron", "ron"),
    ("rum", "ron"),
    ("bulgarian", "bul"),
    ("bulgaro", "bul"),
    ("bul", "bul"),
    ("croatian", "hrv"),
    ("croata", "hrv"),
    ("hrv", "hrv"),
    ("serbian", "srp"),
    ("serbio", "srp"),
    ("srp", "srp"),
    ("slovenian", "slv"),
    ("esloveno", "slv"),
    ("slv", "slv"),
    ("ukrainian", "ukr"),
    ("ucraniano", "ukr"),
    ("ukr", "ukr"),
    ("greek", "ell"),
    ("griego", "ell"),
    ("ell", "ell"),
    ("gre", "ell"),
    ("turkish", "tur"),
    ("turco", "tur"),
    ("tur", "tur"),
    ("hebrew", "heb"),
    ("hebreo", "heb"),
    ("heb", "heb"),
    ("arabic", "ara"),
    ("arabe", "ara"),
    ("ara", "ara"),
    ("persian", "fas"),
    ("persa", "fas"),
    ("fas", "fas"),
    ("hindi", "hin"),
    ("hin", "hin"),
    ("thai", "tha"),
    ("tailandes", "tha"),
    ("tha", "tha"),
    ("vietnamese", "vie"),
    ("vietnamita", "vie"),
    ("vie", "vie"),
    ("indonesian", "ind"),
    ("indonesio", "ind"),
    ("malay", "msa"),
    ("malayo", "msa"),
    ("msa", "msa"),
    ("tagalog", "tgl"),
    ("filipino", "fil"),
    ("dutch", "nld"),
    ("holandes", "nld"),
    ("neerlandes", "nld"),
    ("nld", "nld"),
    ("dut", "nld"),
    ("swedish", "swe"),
    ("sueco", "swe"),
    ("swe", "swe"),
    ("norwegian", "nor"),
    ("noruego", "nor"),
    ("nor", "nor"),
    ("nob", "nor"),
    ("danish", "dan"),
    ("danes", "dan"),
    ("dan", "dan"),
    ("finnish", "fin"),
    ("finlandes", "fin"),
    ("fines", "fin"),
    ("icelandic", "isl"),
    ("islandes", "isl"),
    ("isl", "isl"),
    ("estonian", "est"),
    ("estonio", "est"),
    ("latvian", "lav"),
    ("leton", "lav"),
    ("lav", "lav"),
    ("lithuanian", "lit"),
    ("lituano", "lit"),
    ("lit", "lit"),
    ("tamil", "tam"),
    ("telugu", "tel"),
    ("tel", "tel"),
    ("bengali", "ben"),
    ("urdu", "urd"),
    ("urd", "urd"),
    ("cantonese", "yue"),
    ("cantones", "yue"),
    ("yue", "yue"),
    ("mandarin", "zho"),
    ("cmn", "zho"),
];

fn fold_latin_accents(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            other => other,
        })
        .collect()
}

static FILENAME_LANG_MAP: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| FILENAME_LANG_TOKENS.iter().copied().collect());

static BRACKET_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\[\]]{1,48})\]").expect("bracket tag"));

/// Short 2-letter ISO codes accepted ONLY inside explicit `[...]` technical
/// tags (e.g. `[ES]`, `[ES-EN]`, `[VO]`), never in free title prose.
fn bracket_two_letter(tok: &str) -> Option<&'static str> {
    Some(match tok {
        "es" => "spa",
        "en" => "eng",
        "fr" => "fra",
        "de" => "deu",
        "it" => "ita",
        "ja" | "jp" => "jpn",
        "ko" => "kor",
        "pt" => "por",
        "ca" => "cat",
        "eu" => "eus",
        "gl" => "glg",
        "ru" => "rus",
        "hu" => "hun",
        "pl" => "pol",
        "cs" => "ces",
        "nl" => "nld",
        "sv" => "swe",
        "da" => "dan",
        "fi" => "fin",
        "tr" => "tur",
        "he" => "heb",
        "ar" => "ara",
        "zh" => "zho",
        "uk" => "ukr",
        "el" => "ell",
        "ro" => "ron",
        "bg" => "bul",
        _ => return None,
    })
}

/// Returns true when a 3-letter language token is short enough to collide with
/// ordinary title words (`por`, `cast`, `cat`, `lat`, `ita`, `chi`, `ing`, ...)
/// and should therefore only be matched inside the technical tail (after a year,
/// episode marker, bracket or media stopword) unless a known title was stripped.
#[inline]
fn is_ambiguous_short_lang_token(tok: &str) -> bool {
    tok.len() <= 4
}

/// Returns true when `tok` marks the start of a release's technical tail
/// (year, resolution, codec, episode marker or common release tag).
#[inline]
fn starts_technical_tail(tok: &str) -> bool {
    if tok.len() == 4
        && tok.bytes().all(|b| b.is_ascii_digit())
        && let Ok(y) = tok.parse::<i32>()
        && (1900..=2099).contains(&y)
    {
        return true;
    }
    if matches!(
        tok,
        "2160p"
            | "m2160p"
            | "4k"
            | "uhd"
            | "1080p"
            | "1080i"
            | "m1080p"
            | "720p"
            | "720i"
            | "m720p"
            | "576p"
            | "480p"
            | "sd"
            | "hd"
            | "bluray"
            | "bdrip"
            | "bdremux"
            | "brrip"
            | "remux"
            | "web"
            | "webdl"
            | "webrip"
            | "hdtv"
            | "dvdrip"
            | "microhd"
            | "microuhd"
            | "x264"
            | "x265"
            | "h264"
            | "h265"
            | "hevc"
            | "avc"
            | "av1"
            | "hdr"
            | "hdr10"
            | "dv"
            | "dovi"
            | "ac3"
            | "eac3"
            | "ddp"
            | "ddp5"
            | "dd5"
            | "dts"
            | "dtshd"
            | "aac"
            | "atmos"
            | "truehd"
            | "dual"
            | "multi"
            | "vose"
            | "subs"
            | "subtitulado"
    ) {
        return true;
    }
    // Episode markers like `s01e02`, `1x02`, `t01e02`
    let b = tok.as_bytes();
    if b.len() >= 4 && (b[0] == b's' || b[0] == b't') && b[1].is_ascii_digit() && b.contains(&b'e')
    {
        return true;
    }
    if let Some((l, r)) = tok.split_once('x')
        && !l.is_empty()
        && !r.is_empty()
        && l.len() <= 2
        && r.len() <= 3
        && l.bytes().all(|c| c.is_ascii_digit())
        && r.bytes().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

/// Strips the known media title (case- and accent-insensitive) from `filename`
/// before scanning for audio language tags, so titles like *"El paciente
/// inglés"* never trigger false `eng` audio tags. Short/ambiguous tokens like
/// `por` (*"Por un puñado..."*) or `cast` (*"Cast Away"*) are only accepted in
/// the technical tail (after a year, episode marker, bracket or release tag)
/// when the title is not yet known.
pub fn detect_filename_languages(filename: &str, known_titles: &[&str]) -> Vec<String> {
    let folded = fold_latin_accents(&filename.to_lowercase());
    let mut tokens: Vec<(usize, &str)> = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in folded.char_indices() {
        if c.is_alphanumeric() {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            tokens.push((s, &folded[s..i]));
        }
    }
    if let Some(s) = start {
        tokens.push((s, &folded[s..]));
    }
    // Blank out any contiguous token sequence matching a known title (zero regex compile).
    let mut stripped_known = false;
    for title in known_titles {
        let t = title.trim();
        if t.len() < 3 {
            continue;
        }
        let tf = fold_latin_accents(&t.to_lowercase());
        let twords: Vec<&str> = tf
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        if twords.is_empty() || twords.len() > tokens.len() {
            continue;
        }
        let mut i = 0;
        while i + twords.len() <= tokens.len() {
            if (0..twords.len()).all(|k| tokens[i + k].1 == twords[k]) {
                for slot in &mut tokens[i..i + twords.len()] {
                    slot.1 = "";
                }
                stripped_known = true;
                i += twords.len();
            } else {
                i += 1;
            }
        }
    }
    let first_bracket = folded.find(['[', '(']);
    let mut in_tail = stripped_known;
    let mut out: Vec<String> = Vec::new();
    for (pos, token) in tokens {
        if token.is_empty() {
            continue;
        }
        if !in_tail && (starts_technical_tail(token) || first_bracket.is_some_and(|b| pos >= b)) {
            in_tail = true;
        }
        if let Some(&code) = FILENAME_LANG_MAP.get(token) {
            if is_ambiguous_short_lang_token(token) && !in_tail {
                continue;
            }
            if !out.iter().any(|existing| existing == code) {
                out.push(code.to_string());
            }
        }
    }
    // Also detect explicit 2-letter codes inside `[...]` technical tags (e.g. `[ES]`, `[ES-EN]`).
    if folded.contains('[') {
        for cap in BRACKET_TAG_RE.captures_iter(&folded) {
            let inner = &cap[1];
            // Skip subtitle brackets like `[Subs- Spa, Eng]`
            if inner.trim_start().starts_with("sub") {
                continue;
            }
            for tok in inner.split(|c: char| !c.is_alphanumeric()) {
                if let Some(code) = bracket_two_letter(tok)
                    && !out.iter().any(|existing| existing == code)
                {
                    out.push(code.to_string());
                }
            }
        }
    }
    out
}

/// Result of cross-checking real audio track languages from container headers
/// against language tags found in the filename.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanguageCrossCheck {
    /// Final ISO 639-2/T language codes (compatible with Palantir/tmm; `lat`
    /// collapses to `spa` in `languages` while setting `latino_hint = true`).
    pub languages: Vec<String>,
    /// True when the filename explicitly states Latino (`lat`/`latino`) while
    /// container headers only report generic `spa` (or nothing).
    pub latino_hint: bool,
    /// True when header tracks explicitly disagree with the languages promised
    /// by the filename (e.g. filename says `Castellano` but MKV only has `eng`).
    pub mismatch: bool,
}

/// Cross-checks container audio track languages (`header_langs`, one entry per
/// audio track, empty string = `und`) with `filename_langs` (from
/// [`detect_filename_languages`]).
pub fn cross_check_languages(
    header_langs: &[String],
    filename_langs: &[String],
) -> LanguageCrossCheck {
    let latino_hint = filename_langs.iter().any(|l| l == "lat");
    let fname_iso: Vec<String> = {
        let mut v = Vec::new();
        for l in filename_langs {
            let iso = if l == "lat" { "spa" } else { l.as_str() };
            if !v.iter().any(|x| x == iso) {
                v.push(iso.to_string());
            }
        }
        v
    };

    let known_header: Vec<String> = header_langs
        .iter()
        .filter(|l| !l.trim().is_empty())
        .cloned()
        .collect();
    let und_count = header_langs.iter().filter(|l| l.trim().is_empty()).count();

    if known_header.is_empty() {
        // Container had no language metadata at all: trust filename tags.
        return LanguageCrossCheck {
            languages: fname_iso,
            latino_hint,
            mismatch: false,
        };
    }

    let mut merged = known_header.clone();
    let mut missing_from_header: Vec<&str> = Vec::new();
    for fl in &fname_iso {
        if !merged.iter().any(|h| h == fl) {
            missing_from_header.push(fl.as_str());
        }
    }

    let mismatch = if missing_from_header.is_empty() {
        false
    } else if missing_from_header.len() <= und_count {
        // Unlabelled (`und`) tracks can absorb the extra languages announced by
        // the filename without contradiction.
        for fl in missing_from_header {
            merged.push(fl.to_string());
        }
        false
    } else {
        true
    };

    LanguageCrossCheck {
        languages: merged,
        latino_hint,
        mismatch,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn filename_languages_cover_common_tracks() {
        let name = "Regreso al futuro (1985) [tmdbid=105] 1080p [eng, spa, fra, hun, ita, por] [EAC3] (h264).mkv";
        assert_eq!(
            super::detect_filename_languages(name, &["Regreso al futuro"]),
            ["eng", "spa", "fra", "hun", "ita", "por"]
        );
        let name = "Film.2020.1080p.Polaco.Turco.Hebreo.Valenciano.mkv";
        assert_eq!(
            super::detect_filename_languages(name, &[]),
            ["pol", "tur", "heb", "cat"]
        );
        assert_eq!(
            super::detect_filename_languages("Film (2020) [HU-PL].mkv", &[]),
            ["hun", "pol"]
        );
        // names before the technical tail are not languages
        assert!(super::detect_filename_languages("Ben Dan Pol (2020).mkv", &[]).is_empty());
    }

    use super::*;

    #[test]
    fn mediainfo_values() {
        assert_eq!(parse_language_from_string("es"), "spa");
        assert_eq!(parse_language_from_string("en"), "eng");
        assert_eq!(parse_language_from_string("es-419"), "spa");
        assert_eq!(parse_language_from_string("ja"), "jpn");
        assert_eq!(parse_language_from_string("fr"), "fra");
        assert_eq!(parse_language_from_string("de / de"), "deu");
        assert_eq!(parse_language_from_string("ger"), "deu");
        assert_eq!(parse_language_from_string("Spanish"), "spa");
        assert_eq!(parse_language_from_string("pt-BR"), "pob");
        assert_eq!(parse_language_from_string("und"), "");
        assert_eq!(parse_language_from_string(""), "");
    }

    #[test]
    fn file_names_and_title_stripping() {
        assert_eq!(parse_language_from_string("movie.title.2020.es"), "spa");
        assert_eq!(parse_language_from_string("movie title spanish"), "spa");
        assert_eq!(parse_language_from_string("movie.eng"), "eng");
        assert_eq!(parse_language_from_string("movie part ii"), "");
        assert_eq!(parse_language_from_string("movie.title"), "");

        // Title word "inglés" must not become audio language `eng`
        let langs = detect_filename_languages(
            "El.paciente.ingles.1996.1080p.Castellano.mkv",
            &["El paciente inglés", "El paciente ingles"],
        );
        assert_eq!(langs, vec!["spa"]);

        let dual = detect_filename_languages("Dune.2021.2160p.Dual.Latino.Ingles.mkv", &["Dune"]);
        assert_eq!(dual, vec!["lat", "eng"]);

        // Ambiguous short tokens in title prose must NOT trigger false languages
        assert!(detect_filename_languages("Por un puñado de dólares.mkv", &[]).is_empty());
        assert!(detect_filename_languages("Cast.Away.2000.1080p.mkv", &[]).is_empty());
        // Explicit bracketed `[ES]` tag IS detected
        assert_eq!(
            detect_filename_languages("Sleepy Hollow (2013) - 2x02 [720p][ES].mkv", &[]),
            vec!["spa"]
        );
    }

    #[test]
    fn cross_check_detects_mismatch_and_fills_und() {
        // Header only has `eng`, filename promised `spa` -> mismatch!
        let r = cross_check_languages(&["eng".into()], &["spa".into()]);
        assert!(r.mismatch);
        assert_eq!(r.languages, vec!["eng"]);

        // Header has `eng` + one unlabelled track (`""`), filename says `spa` -> fills `und`!
        let r = cross_check_languages(&["eng".into(), String::new()], &["spa".into()]);
        assert!(!r.mismatch);
        assert_eq!(r.languages, vec!["eng", "spa"]);

        // Header has `spa`, filename says `lat` -> no mismatch, sets latino_hint
        let r = cross_check_languages(&["spa".into()], &["lat".into()]);
        assert!(!r.mismatch);
        assert!(r.latino_hint);
        assert_eq!(r.languages, vec!["spa"]);
    }
}
