//! Language detection from franc 6.2.0's MIT-licensed models, used by Electron.
//! Model blob c8b64aec29f74a95edaaaa02c86138677ca8eb2a; script blob d15b208625ec51af39dcc528762f8d6c4deb5ed7.
//! No lyrics are stored by the classifier. See FRANC_LICENSE.txt.
use std::{collections::{HashMap, HashSet}, sync::OnceLock};

const MODELS: &str = include_str!("franc_models.tsv");
const SCRIPTS: &str = include_str!("franc_scripts.tsv");
const LANGUAGES: &[(&str, &str, &str, &str)] = &[
    ("-", "Any language", "", ""),
    ("russian", "Russian", "rus", "русские песни"),
    ("english", "English", "eng", "English language hits"),
    ("instrumental", "Instrumental", "", "instrumental music"),
    ("ukrainian", "Ukrainian", "ukr", "українські пісні"),
    ("es", "Spanish", "spa", "canciones en español"),
    ("fr", "French", "fra", "chansons françaises"),
    ("de", "German", "deu", "deutsche Lieder"),
    ("it", "Italian", "ita", "canzoni italiane"),
    ("pt", "Portuguese", "por", "músicas em português"),
    ("pl", "Polish", "pol", "polskie piosenki"),
    ("tr", "Turkish", "tur", "Türkçe şarkılar"),
    ("ja", "Japanese", "jpn", "日本語の曲"),
    ("ko", "Korean", "kor", "한국어 노래"),
    ("zh", "Chinese", "cmn", "华语歌曲"),
    ("hi", "India (Hindi and regional languages)", "hin", "हिंदी गाने"),
    ("ar", "Arabic", "arb", "أغاني عربية"),
    ("kk", "Kazakh", "kaz", "қазақша әндер"),
    ("be", "Belarusian", "bel", "беларускія песні"),
    ("nl", "Dutch", "nld", "Nederlandstalige liedjes"),
    ("sv", "Swedish", "swe", "svenska låtar"),
    ("el", "Greek", "ell", "ελληνικά τραγούδια"),
    ("he", "Hebrew", "heb", "שירים בעברית"),
    ("th", "Thai", "tha", "เพลงไทย"),
    ("vi", "Vietnamese", "vie", "bài hát tiếng Việt"),
    ("id", "Indonesia (Indonesian, Javanese, Sundanese)", "ind", "lagu bahasa Indonesia"),
    ("ro", "Romanian", "ron", "melodii românești"),
    ("cs", "Czech", "ces", "české písničky"),
    ("da", "Danish", "dan", "danske sange"),
    ("no", "Norwegian", "nob", "norske sanger"),
    ("fi", "Finnish", "fin", "suomalaisia kappaleita"),
    ("et", "Estonian", "est", "eestikeelsed laulud"),
    ("ms", "Malay", "zlm", "lagu bahasa Melayu"),
    ("sw", "Swahili", "swh", "nyimbo za Kiswahili"),
    ("lv", "Latvian", "lvs", "dziesmas latviešu valodā"),
    ("lt", "Lithuanian", "lit", "lietuviškos dainos"),
    ("hu", "Hungarian", "hun", "magyar dalok"),
    ("sk", "Slovak", "slk", "slovenské piesne"),
    ("hr", "Croatian", "hrv", "hrvatske pjesme"),
    ("sr", "Serbian", "srp", "српске песме"),
    ("bg", "Bulgarian", "bul", "български песни"),
    ("hy", "Armenian", "hye", "հայերեն երգեր"),
    ("ka", "Georgian", "kat", "ქართული სიმღერები"),
    ("fa", "Persian", "pes", "آهنگ های فارسی"),
    ("bn", "Bangla", "ben", "বাংলা গান"),
    ("ta", "Tamil", "tam", "தமிழ் பாடல்கள்"),
    ("tl", "Filipino", "tgl", "mga kantang Tagalog"),
    ("az", "Azerbaijani", "azj", "azərbaycanca mahnılar"),
    ("uz", "Uzbek", "uzn", "o‘zbekcha qo‘shiqlar"),
    ("ky", "Kyrgyz", "kir", "кыргызча ырлар"),
    ("tg", "Tajik", "tgk", "сурудҳои тоҷикӣ"),
    ("tk", "Turkmen", "tuk", "türkmen aýdymlary"),
    ("mn", "Mongolian", "khk", "монгол дуунууд"),
    ("ur", "Urdu", "urd", "اردو گانے"),
    ("ne", "Nepali", "npi", "नेपाली गीतहरू"),
    ("my", "Burmese", "mya", "မြန်မာသီချင်းများ"),
    ("km", "Khmer", "khm", "ចម្រៀងខ្មែរ"),
    ("lo", "Lao", "lao", "ເພງລາວ"),
    ("ps", "Pashto", "pbu", "پښتو سندرې"),
    ("sq", "Albanian", "als", "këngë shqip"),
    ("bs", "Bosnian", "bos", "bosanske pjesme"),
    ("mk", "Macedonian", "mkd", "македонски песни"),
    ("sl", "Slovenian", "slv", "slovenske pesmi"),
    ("af", "Afrikaans", "afr", "Afrikaanse liedjies"),
    ("am", "Amharic", "amh", "የአማርኛ ዘፈኖች"),
    ("so", "Somali", "som", "heeso Soomaali"),
    ("ha", "Hausa", "hau", "waƙoƙin Hausa"),
    ("sn", "Shona", "sna", "nziyo dzechiShona"),
    ("rw", "Kinyarwanda", "kin", "indirimbo z'Ikinyarwanda"),
    ("ln", "Lingala", "lin", "nzembo ya Lingála"),
    ("wo", "Wolof", "wol", "woy yi ci Wolof"),
    ("ca", "Catalan", "cat", "cançons en català"),
    ("ht", "Haitian Creole", "hat", "chante an kreyòl ayisyen"),
    ("qu", "Quechua", "quz", "runasimi takikuna"),
    ("ay", "Aymara", "ayr", "aymara kirkinaka"),
    ("tpi", "Tok Pisin", "tpi", "ol singsing long Tok Pisin"),
    ("ckb", "Sorani Kurdish", "ckb", "گۆرانیی سۆرانی"),
    ("ny", "Chichewa", "nya", "nyimbo za Chichewa"),
    ("rn", "Kirundi", "run", "indirimbo z'ikirundi"),
    ("lg", "Luganda", "lug", "ennyimba za Luganda"),
    ("tn", "Tswana", "tsn", "dipina tsa Setswana"),
    ("st", "Southern Sotho", "sot", "lipina tsa Sesotho"),
    ("bem", "Bemba", "bem", "inyimbo sha Chibemba"),
    ("sg", "Sango", "sag", "bia na Sängö"),
    ("mos", "Mooré", "mos", "chansons en mooré"),
    ("bm", "Bambara", "bam", "donkili bamanankan"),
    ("tem", "Temne", "tem", "Temne traditional songs"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Language(usize);
impl Language {
    pub fn from_index(index: i32) -> Self {
        usize::try_from(index).ok().filter(|&i| i < LANGUAGES.len()).map(Self).unwrap_or_default()
    }
    pub fn from_key(key: &str) -> Self {
        let key = match key { "foreign" => "english", "gu" | "mr" | "kn" | "ml" | "te" | "pa" => "hi", "jv" | "su" => "id", _ => key };
        Self(LANGUAGES.iter().position(|row| row.0 == key).unwrap_or(0))
    }
    pub fn from_context(context: Option<&str>) -> Self {
        Self::from_key(context.and_then(|ctx| ctx.strip_prefix("radio:vibe:")).and_then(|ctx| ctx.split(':').nth(2)).unwrap_or("-"))
    }
    pub fn index(self) -> i32 { self.0 as i32 }
    pub fn key(self) -> &'static str { LANGUAGES[self.0].0 }
    pub fn label(self) -> &'static str { LANGUAGES[self.0].1 }
    pub fn query(self) -> &'static str { LANGUAGES[self.0].3 }
    pub fn any(self) -> bool { self.0 == 0 }
    pub fn instrumental(self) -> bool { self.key() == "instrumental" }
    pub fn from_model(model: &str) -> Verdict {
        let region = match model { "guj" | "mar" | "kan" | "mal" | "tel" | "pan" => Some("hi"), "jav" | "sun" => Some("id"), _ => None };
        if let Some(key) = region { return Verdict::Language(Self::from_key(key)); }
        LANGUAGES.iter().position(|row| !row.2.is_empty() && row.2 == model)
            .map(|index| Verdict::Language(Self(index))).unwrap_or(Verdict::Other)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verdict { Unknown, Other, Language(Language) }

type Script = (&'static str, Vec<(u32,u32)>);
fn scripts() -> &'static [Script] {
    static DATA: OnceLock<Vec<Script>> = OnceLock::new();
    DATA.get_or_init(|| SCRIPTS.lines().filter_map(|line| {
        let (name, ranges) = line.split_once('\t')?;
        let ranges = ranges.split(',').filter_map(|entry| {
            let (start, end) = entry.split_once('-').unwrap_or((entry,entry));
            Some((u32::from_str_radix(start,16).ok()?, u32::from_str_radix(end,16).ok()?))
        }).collect();
        Some((name, ranges))
    }).collect())
}

fn top_script(text: &str) -> Option<&'static str> {
    let chars: Vec<_> = text.chars().take(2048).map(|c| c as u32).collect();
    let mut best = None;
    let mut count = 0;
    for (name, ranges) in scripts() {
        let hits = chars.iter().filter(|&&c| ranges.iter().any(|&(a,b)| a <= c && c <= b)).count();
        if hits > count { best = Some(*name); count = hits; }
    }
    best
}

fn clean(text: &str) -> Vec<char> {
    let mut output = vec![' '];
    for ch in text.chars().take(2048).flat_map(char::to_lowercase) {
        let ch = if ch.is_whitespace() || ('!'..='@').contains(&ch) { ' ' } else { ch };
        if ch != ' ' || output.last() != Some(&' ') { output.push(ch); }
    }
    if output.last() != Some(&' ') { output.push(' '); }
    output
}

fn franc(text: &str) -> Option<&'static str> {
    let script = top_script(text)?;
    let mut counts = HashMap::<String, i64>::new();
    for gram in clean(text).windows(3) { *counts.entry(gram.iter().collect()).or_default() += 1; }
    if counts.is_empty() { return None; }
    let base = 300 * counts.len() as i64;
    let mut best: Option<(&str,i64)> = None;
    for line in MODELS.lines() {
        let mut fields = line.splitn(3, '\t');
        if fields.next()? != script { continue; }
        let model = fields.next()?;
        let terms = fields.next()?;
        let mut distance = base;
        let mut seen = HashSet::new();
        for (rank, trigram) in terms.split('|').enumerate() {
            if !seen.insert(trigram) { continue; }
            if let Some(&count) = counts.get(trigram) { distance += (count - rank as i64 - 1).abs() - 300; }
        }
        if best.is_none_or(|(_, score)| distance < score) { best = Some((model, distance)); }
    }
    best.map(|(model,_)| model).or_else(|| if script.len() == 3 { Some(script) } else { None })
}

pub fn script_verdict(text: &str, min_letters: usize) -> Verdict {
    // Drop lyric section labels, just as the original does.
    let mut body = String::new();
    let mut bracket = false;
    for ch in text.chars().take(4000) {
        match ch { '[' => { bracket = true; body.push(' '); }, ']' => bracket = false,
            '\n' => { bracket = false; body.push(' '); }, _ if !bracket => body.push(ch), _ => {} }
    }
    let letters = body.chars().filter(|c| c.is_alphabetic()).count();
    if letters < min_letters { return Verdict::Unknown; }
    let lower = body.to_lowercase();
    let cyrillic = lower.chars().filter(|c| ('\u{0400}'..='\u{04ff}').contains(c)).count();
    if cyrillic * 10 >= letters * 6 {
        let count = |chars: &str| lower.chars().filter(|&ch| chars.contains(ch)).count();
        if count("әғқңөұүһ") >= 2 { return Verdict::Language(Language::from_key("kk")); }
        if count("ў") >= 2 { return Verdict::Language(Language::from_key("be")); }
        if count("їєґ") > 0 && count("іїєґ") >= 2 { return Verdict::Language(Language::from_key("ukrainian")); }
    }
    const ESTONIAN: &str = "mina sina mulle sulle minu sinu olen oled ainult palju alati jälle ikka meie teie nende pole täna õhtu õhtul laulan laulud laulame laulu tuleb läheb sind mind juures tahan valgus tagasi kõrval kuid olla mõtlen öö";
    let words: HashSet<_> = lower.split(|c: char| !c.is_alphabetic()).filter(|word| !word.is_empty()).collect();
    let hits = ESTONIAN.split_whitespace().filter(|word| words.contains(word)).count();
    if hits >= 4 || (hits >= 2 && lower.contains('õ')) { return Verdict::Language(Language::from_key("et")); }
    franc(&body).map(Language::from_model).unwrap_or(Verdict::Unknown)
}

pub fn title_fallback(title: &str, artist: &str, language: Language) -> bool {
    let lower = title.to_lowercase();
    if language.instrumental() {
        return lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').any(|word| word == "instrumental")
            || ["инструментал", "(без слов)", "[без слов]", "без вокала"].iter().any(|term| lower.contains(term));
    }
    let name = format!("{title} {artist}");
    let from_name = script_verdict(&name, 35);
    if from_name != Verdict::Unknown { return from_name == Verdict::Language(language); }
    let name = name.to_lowercase();
    if name.chars().any(|c| "іїєґ".contains(c)) { return language.key() == "ukrainian"; }
    if name.chars().any(|c| "ўәғқңөұүһђјљњћџѓќѕ".contains(c)) { return false; }
    language.key() == "russian" && name.chars().any(|c| ('\u{0400}'..='\u{04ff}').contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_filters_and_region_aliases() {
        assert_eq!(LANGUAGES.len(), 87);
        assert_eq!(Language::from_key("foreign"), Language::from_key("english"));
        assert_eq!(Language::from_model("guj"), Verdict::Language(Language::from_key("hi")));
        assert_eq!(Language::from_model("sun"), Verdict::Language(Language::from_key("id")));
        assert!(!title_fallback("Song", "Artist", Language::from_key("english")));
        let instrumental = Language::from_key("instrumental");
        assert!(!title_fallback("Песня без слов", "Кино", instrumental));
        assert!(title_fallback("Весна (без слов)", "Группа", instrumental));
    }
    #[test]
    fn classifies_lyrics_instead_of_latin_names() {
        for (text, key) in [
            ("Моя душа летит над городом, я не знаю где ты сейчас, но помню каждый наш день и каждую ночь", "russian"),
            ("Це моя країна і мої пісні, я люблю її щодня, і в моєму серці є надія", "ukrainian"),
            ("When the morning comes I know that the sunlight will shine through the window. I want to be with you and I will always remember the things that we have done together.", "english"),
            ("Hoy me siento feliz porque estoy contigo y quiero caminar por las calles de nuestra ciudad", "es"),
            ("Mina olen siin ja sina oled alati minu kõrval, täna mõtlen sinu peale ja tahan laulan koos", "et"),
        ] { assert_eq!(script_verdict(text, 20), Verdict::Language(Language::from_key(key)), "{text}"); }
        assert_eq!(script_verdict("123", 20), Verdict::Unknown);
    }
}
