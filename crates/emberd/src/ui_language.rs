//! Diagnostics from the bundled CLI inherit the language selected for Ember.app.
pub fn text<'a>(english: &'a str, chinese: &'a str) -> &'a str {
    if english_ui() { english } else { chinese }
}

pub fn english_ui() -> bool {
    // The app supplies its selected language. Direct CLI calls use the terminal's
    // message locale, and keep the historical Chinese default for an unspecified locale.
    let language = ["EMBER_UI_LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"].into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|s| !s.is_empty()));
    language.is_some_and(|s| s.split(['_', '-', '.']).next() == Some("en"))
}

macro_rules! message {
    ($english:literal, $chinese:literal $(, $arg:expr)* $(,)?) => {
        if $crate::ui_language::english_ui() {
            format!($english $(, $arg)*)
        } else {
            format!($chinese $(, $arg)*)
        }
    };
}
pub(crate) use message;
