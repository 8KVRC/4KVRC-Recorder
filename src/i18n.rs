//! 表示する言葉の切り替え。
//!
//! OS の表示言語に合わせて、日本語・簡体中国語・繁体中国語・韓国語・英語のどれかで表示する。
//! それ以外の言語では英語にする。ログにだけ書く文は切り替えない。
//!
//! 動作確認用に、環境変数 `VRC4K_LANG` (`ja`・`zh-Hans`・`zh-Hant`・`ko`・`en` など) で言語を指定できる。

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Japanese,
    SimplifiedChinese,
    TraditionalChinese,
    Korean,
    English,
}

/// 表示に使う言語。最初に呼ばれたときに決め、以後は変えない。
pub fn language() -> Language {
    // テストは表示言語によらず日本語の文で確かめる。
    if cfg!(test) {
        return Language::Japanese;
    }
    static LANGUAGE: OnceLock<Language> = OnceLock::new();
    *LANGUAGE.get_or_init(detect)
}

fn detect() -> Language {
    if let Some(name) = std::env::var("VRC4K_LANG").ok().filter(|name| !name.is_empty()) {
        return from_locale_name(&name);
    }
    from_lang_id(unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() })
}

/// LANGID (下位 10 ビットが主言語、上位 6 ビットが副言語) から選ぶ。
fn from_lang_id(id: u16) -> Language {
    const LANG_CHINESE: u16 = 0x04;
    const LANG_JAPANESE: u16 = 0x11;
    const LANG_KOREAN: u16 = 0x12;
    match (id & 0x3ff, id >> 10) {
        (LANG_JAPANESE, _) => Language::Japanese,
        (LANG_KOREAN, _) => Language::Korean,
        // 副言語 0x02 (中国)・0x04 (シンガポール)・0x00 (zh-Hans) は簡体字、
        // 0x01 (台湾)・0x03 (香港)・0x05 (マカオ)・0x1f (zh-Hant) は繁体字。
        (LANG_CHINESE, 0x01 | 0x03 | 0x05 | 0x1f) => Language::TraditionalChinese,
        (LANG_CHINESE, _) => Language::SimplifiedChinese,
        _ => Language::English,
    }
}

/// `ja-JP`・`zh-Hant-TW`・`zh_CN` のような名前から選ぶ。
fn from_locale_name(name: &str) -> Language {
    let lower = name.to_ascii_lowercase().replace('_', "-");
    let mut parts = lower.split('-');
    match parts.next().unwrap_or_default() {
        "ja" => Language::Japanese,
        "ko" => Language::Korean,
        "zh" => {
            let rest: Vec<&str> = parts.collect();
            if rest.iter().any(|part| matches!(*part, "hant" | "tw" | "hk" | "mo")) {
                Language::TraditionalChinese
            } else {
                Language::SimplifiedChinese
            }
        }
        _ => Language::English,
    }
}

/// 5 つの言語の文から、表示する言語のものを `format!` して返す。
///
/// ```ignore
/// tr!(ja: "{name}を開けません。", zh_hans: "无法打开{name}。", zh_hant: "無法開啟{name}。",
///     ko: "{name}을(를) 열 수 없습니다.", en: "Could not open {name}.")
/// ```
macro_rules! tr {
    (ja: $ja:literal, zh_hans: $hans:literal, zh_hant: $hant:literal, ko: $ko:literal, en: $en:literal $(, $arg:expr)* $(,)?) => {
        match $crate::i18n::language() {
            $crate::i18n::Language::Japanese => format!($ja $(, $arg)*),
            $crate::i18n::Language::SimplifiedChinese => format!($hans $(, $arg)*),
            $crate::i18n::Language::TraditionalChinese => format!($hant $(, $arg)*),
            $crate::i18n::Language::Korean => format!($ko $(, $arg)*),
            $crate::i18n::Language::English => format!($en $(, $arg)*),
        }
    };
}
pub(crate) use tr;

/// 文のあとに詳しい内容 (エラーの文など) を続ける。
/// 日本語・中国語は句点のあとにそのまま、韓国語・英語は空白を挟む。
pub fn with_detail(message: String, detail: impl std::fmt::Display) -> String {
    let detail = detail.to_string();
    if detail.is_empty() {
        return message;
    }
    match language() {
        Language::Japanese | Language::SimplifiedChinese | Language::TraditionalChinese => format!("{message}{detail}"),
        Language::Korean | Language::English => format!("{message} {detail}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang_ids_map_to_supported_languages() {
        assert_eq!(from_lang_id(0x0411), Language::Japanese); // ja-JP
        assert_eq!(from_lang_id(0x0412), Language::Korean); // ko-KR
        assert_eq!(from_lang_id(0x0804), Language::SimplifiedChinese); // zh-CN
        assert_eq!(from_lang_id(0x1004), Language::SimplifiedChinese); // zh-SG
        assert_eq!(from_lang_id(0x0004), Language::SimplifiedChinese); // zh-Hans
        assert_eq!(from_lang_id(0x0404), Language::TraditionalChinese); // zh-TW
        assert_eq!(from_lang_id(0x0c04), Language::TraditionalChinese); // zh-HK
        assert_eq!(from_lang_id(0x1404), Language::TraditionalChinese); // zh-MO
        assert_eq!(from_lang_id(0x7c04), Language::TraditionalChinese); // zh-Hant
        assert_eq!(from_lang_id(0x0409), Language::English); // en-US
        assert_eq!(from_lang_id(0x040c), Language::English); // fr-FR は英語にする
    }

    #[test]
    fn locale_names_map_to_supported_languages() {
        assert_eq!(from_locale_name("ja"), Language::Japanese);
        assert_eq!(from_locale_name("ko-KR"), Language::Korean);
        assert_eq!(from_locale_name("zh-Hans"), Language::SimplifiedChinese);
        assert_eq!(from_locale_name("zh_CN"), Language::SimplifiedChinese);
        assert_eq!(from_locale_name("zh-Hant-HK"), Language::TraditionalChinese);
        assert_eq!(from_locale_name("zh-TW"), Language::TraditionalChinese);
        assert_eq!(from_locale_name("de-DE"), Language::English);
    }

    #[test]
    fn tr_formats_arguments() {
        let name = "x";
        assert_eq!(tr!(ja: "{name}と{}", zh_hans: "{}", zh_hant: "{}", ko: "{}", en: "{}", 1), "xと1");
    }
}
