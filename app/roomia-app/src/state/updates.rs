//! The Settings About page's update check, with no GPUI types: the build's facts (embedded by
//! `build.rs`), the newest release on GitHub, and how the two compare.
//!
//! The request goes through the system `curl` (no shell): it sends no cookie, no token and no
//! room or user data, only the User-Agent `roomia-app`. [`check`] takes the fetch as an argument
//! so tests feed it fixed JSON text.

use chrono::{DateTime, FixedOffset};
use serde::Deserialize;

mod words {
    use roomia_i18n::t;

    pub fn handled_by(name: &str) -> String {
        t("updates.handled_by", "Updates are handled by {name}").replace("{name}", name)
    }
    pub fn coming_later() -> &'static str {
        t("updates.coming_later", "Coming later")
    }
    pub fn download_page() -> &'static str {
        t("updates.download_page", "Open the download page")
    }
    pub fn build_line(version: &str, tag: &str, commit: &str, date: &str) -> String {
        t(
            "updates.build_line",
            "Version {version}, tag {tag}, commit {commit}, {date}",
        )
        .replace("{version}", version)
        .replace("{tag}", tag)
        .replace("{commit}", commit)
        .replace("{date}", date)
    }
    pub fn up_to_date() -> &'static str {
        t("updates.up_to_date", "Already up to date")
    }
    pub fn newer_available(tag: &str) -> String {
        t("updates.newer_available", "New build available: {tag}").replace("{tag}", tag)
    }
    pub fn no_releases() -> &'static str {
        t("updates.no_releases", "No releases published yet")
    }
    pub fn check_failed(reason: &str) -> String {
        t("updates.check_failed", "Could not check: {reason}").replace("{reason}", reason)
    }
    pub fn cannot_run_curl(error: &str) -> String {
        t("updates.cannot_run_curl", "cannot run curl: {error}").replace("{error}", error)
    }
    pub fn curl_exited(status: &str) -> String {
        t("updates.curl_exited", "curl exited with {status}").replace("{status}", status)
    }
    pub fn reply_not_utf8() -> &'static str {
        t("updates.reply_not_utf8", "the reply is not UTF-8")
    }
    pub fn unexpected_reply(error: &str) -> String {
        t("updates.unexpected_reply", "unexpected reply ({error})").replace("{error}", error)
    }
    pub fn no_tag_name() -> &'static str {
        t("updates.no_tag_name", "the release has no tag_name")
    }
    pub fn no_published_at() -> &'static str {
        t("updates.no_published_at", "the release has no published_at")
    }
    pub fn bad_published_at(error: &str) -> String {
        t("updates.bad_published_at", "bad published_at ({error})").replace("{error}", error)
    }
}

/// Newest release first; pre-releases are included.
pub const RELEASES_URL: &str =
    "https://api.github.com/repos/MatMoreiraG/roomia/releases?per_page=1";
/// The releases page a person downloads from, opened in the browser.
pub const DOWNLOAD_PAGE_URL: &str = "https://github.com/MatMoreiraG/roomia/releases";

/// The label of the About page's link to [`DOWNLOAD_PAGE_URL`].
pub fn download_page_label() -> &'static str {
    words::download_page()
}
/// What `build.rs` writes when git or the tags are missing.
pub const UNKNOWN: &str = "unknown";
const TIMEOUT_SECS: u32 = 10;

/// What this binary was built from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Build {
    pub version: &'static str,
    /// The nearest git tag.
    pub tag: &'static str,
    pub commit: &'static str,
    /// The commit date, RFC 3339.
    pub date: &'static str,
}

pub const BUILD: Build = Build {
    version: env!("CARGO_PKG_VERSION"),
    tag: env!("ROOMIA_GIT_TAG"),
    commit: env!("ROOMIA_GIT_COMMIT"),
    date: env!("ROOMIA_GIT_DATE"),
};

/// The package manager that built this binary, when its package set `ROOMIA_PACKAGE_MANAGER` at
/// build time (a name such as `pacman` or `apt`). A package manager updates the binary itself, so
/// the app names it instead of offering an in-app update.
pub const PACKAGE_MANAGER: Option<&'static str> = option_env!("ROOMIA_PACKAGE_MANAGER");

/// The disabled Update button's tooltip: the package manager's name when the build declared one,
/// else "Coming later". A blank name counts as not set.
pub fn update_button_tooltip(package_manager: Option<&str>) -> String {
    match package_manager.map(str::trim) {
        Some(name) if !name.is_empty() => words::handled_by(name),
        _ => words::coming_later().into(),
    }
}

impl Build {
    /// The About page's build line.
    pub fn line(&self) -> String {
        words::build_line(self.version, self.tag, self.commit, self.date)
    }
}

/// The newest published release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub published: DateTime<FixedOffset>,
}

/// What a check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    UpToDate,
    Newer(String),
    NoReleases,
    Failed(String),
}

impl Outcome {
    /// The About page's result line.
    pub fn text(&self) -> String {
        match self {
            Outcome::UpToDate => words::up_to_date().into(),
            Outcome::Newer(tag) => words::newer_available(tag),
            Outcome::NoReleases => words::no_releases().into(),
            Outcome::Failed(reason) => words::check_failed(reason),
        }
    }
}

/// Gets the text at a URL.
pub trait Fetch {
    fn get(&self, url: &str) -> Result<String, String>;
}

/// The system curl: `-q` skips any `.curlrc`, so no cookie or credential from it is sent.
pub struct Curl;

impl Fetch for Curl {
    fn get(&self, url: &str) -> Result<String, String> {
        let output = roomia_platform::programs::command("curl")
            .args([
                "-q",
                "--silent",
                "--show-error",
                "--fail",
                "--location",
                "--proto",
                "=https",
                "--max-time",
                &TIMEOUT_SECS.to_string(),
                "--user-agent",
                "roomia-app",
                "--header",
                "Accept: application/vnd.github+json",
                url,
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| words::cannot_run_curl(&error.to_string()))?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            let message = message.trim().trim_start_matches("curl: ");
            return Err(if message.is_empty() {
                words::curl_exited(&output.status.to_string())
            } else {
                message.to_owned()
            });
        }
        String::from_utf8(output.stdout).map_err(|_| words::reply_not_utf8().into())
    }
}

/// Fetches the newest release and compares it with `build`. Blocking: run it off the UI thread.
pub fn check(fetch: &impl Fetch, build: &Build) -> Outcome {
    match fetch.get(RELEASES_URL).and_then(|text| parse(&text)) {
        Ok(None) => Outcome::NoReleases,
        Ok(Some(release)) => compare(&release, build),
        Err(reason) => Outcome::Failed(reason),
    }
}

#[derive(Deserialize)]
struct RawRelease {
    tag_name: Option<String>,
    published_at: Option<String>,
}

/// The newest release in the releases list, or `None` when the list is empty.
pub fn parse(text: &str) -> Result<Option<Release>, String> {
    let list: Vec<RawRelease> =
        serde_json::from_str(text).map_err(|error| words::unexpected_reply(&error.to_string()))?;
    let Some(raw) = list.into_iter().next() else {
        return Ok(None);
    };
    let tag = raw
        .tag_name
        .filter(|tag| !tag.is_empty())
        .ok_or_else(words::no_tag_name)?;
    let published = raw.published_at.ok_or_else(words::no_published_at)?;
    let published = DateTime::parse_from_rfc3339(&published)
        .map_err(|error| words::bad_published_at(&error.to_string()))?;
    Ok(Some(Release { tag, published }))
}

/// Up to date when the release is the build's tag, or was published before the build's commit.
pub fn compare(release: &Release, build: &Build) -> Outcome {
    if build.tag != UNKNOWN && release.tag == build.tag {
        return Outcome::UpToDate;
    }
    match DateTime::parse_from_rfc3339(build.date) {
        Ok(built) if release.published < built => Outcome::UpToDate,
        _ => Outcome::Newer(release.tag.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILT: Build = Build {
        version: "0.13.0",
        tag: "v0.13.0",
        commit: "abc1234",
        date: "2026-12-10T12:00:00+01:00",
    };

    struct Fixed(Result<String, String>);

    impl Fetch for Fixed {
        fn get(&self, url: &str) -> Result<String, String> {
            assert_eq!(url, RELEASES_URL);
            self.0.clone()
        }
    }

    fn reply(tag: &str, published: &str) -> String {
        format!(r#"[{{"tag_name":"{tag}","published_at":"{published}","name":"x","draft":false}}]"#)
    }

    fn run(text: &str, build: &Build) -> Outcome {
        check(&Fixed(Ok(text.to_owned())), build)
    }

    #[test]
    fn the_build_tag_is_up_to_date() {
        let text = reply("v0.13.0", "2026-12-11T00:00:00Z");
        assert_eq!(run(&text, &BUILT), Outcome::UpToDate);
    }

    #[test]
    fn a_release_older_than_the_commit_is_up_to_date() {
        let text = reply("v0.12.0", "2026-12-10T10:59:59Z");
        assert_eq!(run(&text, &BUILT), Outcome::UpToDate);
    }

    #[test]
    fn a_later_release_is_newer() {
        let text = reply("v0.14.0", "2026-12-10T11:00:01Z");
        assert_eq!(run(&text, &BUILT), Outcome::Newer("v0.14.0".into()));
        assert_eq!(
            Outcome::Newer("v0.14.0".into()).text(),
            "New build available: v0.14.0"
        );
    }

    #[test]
    fn an_empty_list_has_no_releases() {
        assert_eq!(run("[]", &BUILT), Outcome::NoReleases);
        assert_eq!(Outcome::NoReleases.text(), "No releases published yet");
    }

    #[test]
    fn bad_json_and_a_failed_fetch_cannot_check() {
        assert!(matches!(run("{not json", &BUILT), Outcome::Failed(_)));
        // GitHub's error body (rate limit) is an object, not a list.
        assert!(matches!(
            run(r#"{"message":"API rate limit exceeded"}"#, &BUILT),
            Outcome::Failed(_)
        ));
        let failed = check(&Fixed(Err("timed out".into())), &BUILT);
        assert_eq!(failed, Outcome::Failed("timed out".into()));
        assert_eq!(failed.text(), "Could not check: timed out");
    }

    #[test]
    fn missing_fields_cannot_check() {
        let no_tag = r#"[{"published_at":"2026-12-11T00:00:00Z"}]"#;
        assert_eq!(
            run(no_tag, &BUILT),
            Outcome::Failed("the release has no tag_name".into())
        );
        let no_date = r#"[{"tag_name":"v0.14.0"}]"#;
        assert_eq!(
            run(no_date, &BUILT),
            Outcome::Failed("the release has no published_at".into())
        );
        let bad_date = reply("v0.14.0", "yesterday");
        assert!(matches!(run(&bad_date, &BUILT), Outcome::Failed(_)));
    }

    #[test]
    fn a_build_with_an_unknown_tag_compares_by_date_only() {
        let untagged = Build {
            tag: UNKNOWN,
            ..BUILT
        };
        let unknown_release = reply(UNKNOWN, "2026-12-11T00:00:00Z");
        assert_eq!(
            run(&unknown_release, &untagged),
            Outcome::Newer(UNKNOWN.into())
        );
        let older = reply("v0.12.0", "2026-12-01T00:00:00Z");
        assert_eq!(run(&older, &untagged), Outcome::UpToDate);
        // Neither tag nor date known: a release is reported, never hidden.
        let blind = Build {
            tag: UNKNOWN,
            date: UNKNOWN,
            ..BUILT
        };
        assert_eq!(run(&older, &blind), Outcome::Newer("v0.12.0".into()));
    }

    #[test]
    fn the_build_line_names_every_fact() {
        assert_eq!(
            BUILT.line(),
            "Version 0.13.0, tag v0.13.0, commit abc1234, 2026-12-10T12:00:00+01:00"
        );
    }

    #[test]
    fn the_download_page_is_the_checked_repository() {
        assert_eq!(
            DOWNLOAD_PAGE_URL,
            "https://github.com/MatMoreiraG/roomia/releases"
        );
        assert!(RELEASES_URL.contains("/repos/MatMoreiraG/roomia/releases"));
        assert_eq!(download_page_label(), "Open the download page");
    }

    #[test]
    fn a_package_manager_names_the_update_button() {
        assert_eq!(
            update_button_tooltip(Some("pacman")),
            "Updates are handled by pacman"
        );
        assert_eq!(
            update_button_tooltip(Some("apt")),
            "Updates are handled by apt"
        );
        // A name with surrounding space is still used, without the space.
        assert_eq!(
            update_button_tooltip(Some(" pacman ")),
            "Updates are handled by pacman"
        );
    }

    #[test]
    fn an_unset_or_blank_package_manager_keeps_the_old_tooltip() {
        assert_eq!(update_button_tooltip(None), "Coming later");
        assert_eq!(update_button_tooltip(Some("")), "Coming later");
        assert_eq!(update_button_tooltip(Some("   ")), "Coming later");
    }
}
