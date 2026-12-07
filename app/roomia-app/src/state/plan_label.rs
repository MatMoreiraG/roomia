//! The plan label shown after an account name (`claude2 · Pro`), from `roomia_core::plans`.
//! `settings.json` is read again at most every few seconds, because views ask on every frame.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use roomia_core::{plans, settings::SettingsFile};

const REREAD: Duration = Duration::from_secs(5);

static CACHE: Mutex<Option<(Instant, Option<SettingsFile>)>> = Mutex::new(None);

/// The plan label of `account`, with the `plan_labels.<account>` override from `settings.json`.
pub fn plan_label(account: &str, program: Option<&str>) -> Option<String> {
    let Ok(mut cache) = CACHE.lock() else {
        return plans::plan_label(account, program);
    };
    if cache.as_ref().is_none_or(|(at, _)| at.elapsed() > REREAD) {
        *cache = Some((Instant::now(), SettingsFile::load_default().ok()));
    }
    match cache.as_ref().and_then(|(_, file)| file.as_ref()) {
        Some(file) => plans::plan_label_in(file, account, program),
        None => plans::plan_label(account, program),
    }
}
