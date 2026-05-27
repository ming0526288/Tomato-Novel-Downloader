use anyhow::{Context, Result, anyhow};
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde_json::{Value, json};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::download::models::{BookMeta, ChapterRef};

const MEDABC_PREFIX: &str = "medabc_";
const MEDABC_MOBILE_BASE: &str = "https://m.medabc.com.cn";
const MOBILE_REFERER: &str = "https://m.medabc.com.cn/";
const MOBILE_UA: &str = "Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const REQUEST_INTERVAL: Duration = Duration::from_millis(1800);
const PREWARM_INTERVAL: Duration = Duration::from_millis(2200);
const RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_secs(6),
    Duration::from_secs(12),
    Duration::from_secs(20),
];

fn re_medabc_url() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?i)^https?://(?:m\.)?medabc\.com\.cn/novel/(\d+)(?:/|\.html|/\d+\.html|$)"#)
            .expect("compile medabc url regex")
    })
}

fn re_title() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"<h1[^>]*>\s*([^<]+?)\s*</h1>"#).expect("compile title regex"))
}

fn re_description() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"<meta name="description" content="([^"]+)""#)
            .expect("compile description regex")
    })
}

fn re_cover() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"<meta property="og:image" content="([^"]+)""#).expect("compile cover regex"))
}

fn re_chapter_link() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"<li[^>]*id="chapter"[^>]*>\s*<a href="([^"]+)">([^<]+)</a>"#)
            .expect("compile chapter link regex")
    })
}

fn re_chapter_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(\d+)\.html"#).expect("compile chapter id regex"))
}

fn re_chapter_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"<h1[^>]*class="headline"[^>]*>\s*([^<]+?)\s*</h1>"#)
            .expect("compile chapter name regex")
    })
}

fn re_chapter_content() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?is)<div[^>]*class="content"[^>]*id="txt"[^>]*>(.*?)</div>"#)
            .expect("compile chapter content regex")
    })
}

fn re_notice() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?is)<p[^>]*style="[^"]*color\s*:\s*red[^"]*"[^>]*>.*?</p>"#)
            .expect("compile notice regex")
    })
}

fn shared_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| build_client().expect("build shared medabc client"))
}

fn build_client() -> Result<Client> {
    Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .cookie_store(true)
        .build()
        .context("build medabc reqwest client")
}

#[derive(Debug, Clone)]
pub(crate) struct MedabcBook {
    pub canonical_book_id: String,
    pub meta: BookMeta,
    pub chapters: Vec<ChapterRef>,
    pub raw: Value,
}

#[derive(Debug)]
pub(crate) struct MedabcSession {
    client: Client,
    book_url: String,
    request_gap: Duration,
    last_request_at: Mutex<Option<Instant>>,
}

pub(crate) fn is_medabc_book_id(input: &str) -> bool {
    medabc_numeric_id(input).is_some()
}

pub(crate) fn normalize_medabc_book_id(input: &str) -> Option<String> {
    if let Some(id) = medabc_numeric_id(input) {
        return Some(format!("{MEDABC_PREFIX}{id}"));
    }

    let trimmed = input.trim();
    re_medabc_url()
        .captures(trimmed)
        .and_then(|caps| caps.get(1))
        .map(|m| format!("{MEDABC_PREFIX}{}", m.as_str()))
}

pub(crate) fn medabc_numeric_id(input: &str) -> Option<&str> {
    input
        .trim()
        .strip_prefix(MEDABC_PREFIX)
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
}

pub(crate) fn fetch_book(book_id: &str) -> Result<MedabcBook> {
    let numeric_id = medabc_numeric_id(book_id)
        .ok_or_else(|| anyhow!("invalid medabc book id: {book_id}"))?;
    let canonical_book_id = format!("{MEDABC_PREFIX}{numeric_id}");
    let url = format!("{MEDABC_MOBILE_BASE}/novel/{numeric_id}/");
    let html = fetch_html(shared_client(), &url, Some(MOBILE_REFERER))?;

    let mut chapters = Vec::new();
    let mut raw_chapters = Vec::new();
    for caps in re_chapter_link().captures_iter(&html) {
        let href = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
        let title = html_unescape(caps.get(2).map(|m| m.as_str()).unwrap_or_default())
            .trim()
            .to_string();
        let Some(chapter_id) = re_chapter_id()
            .captures(href)
            .and_then(|m| m.get(1))
            .map(|m| m.as_str().to_string())
        else {
            continue;
        };
        let chapter_url = normalize_chapter_url(numeric_id, href);
        chapters.push(ChapterRef {
            id: chapter_id.clone(),
            title: title.clone(),
        });
        raw_chapters.push(json!({
            "id": chapter_id,
            "title": title,
            "url": chapter_url,
        }));
    }

    if chapters.is_empty() {
        return Err(anyhow!("medabc chapter list is empty"));
    }

    let book_name =
        extract_meta_property(&html, "og:novel:book_name").or_else(|| extract_capture(&html, re_title()));
    let author = extract_meta_property(&html, "og:novel:author");
    let category = extract_meta_property(&html, "og:novel:category");
    let description = extract_capture(&html, re_description());
    let cover_url = extract_capture(&html, re_cover());
    let finished = extract_meta_property(&html, "og:novel:status")
        .map(|status| status.contains("\u{5b8c}\u{7ed3}"));
    let last_chapter_title = extract_meta_property(&html, "og:novel:latest_chapter_name");

    Ok(MedabcBook {
        canonical_book_id,
        meta: BookMeta {
            book_name,
            author,
            description,
            cover_url: cover_url.clone(),
            detail_cover_url: cover_url,
            finished,
            chapter_count: Some(chapters.len()),
            first_chapter_title: chapters.first().map(|ch| ch.title.clone()),
            last_chapter_title,
            category,
            ..BookMeta::default()
        },
        chapters,
        raw: json!({
            "source": "medabc",
            "book_url": url,
            "chapters": raw_chapters,
        }),
    })
}

pub(crate) fn fetch_chapter(chapter_url: &str) -> Result<(String, String)> {
    let html = fetch_html(shared_client(), chapter_url, None)?;
    let title = extract_capture(&html, re_chapter_name())
        .ok_or_else(|| anyhow!("chapter title not found for {chapter_url}"))?;
    let content = re_chapter_content()
        .captures(&html)
        .and_then(|caps| caps.get(1))
        .map(|m| re_notice().replace_all(m.as_str(), "").to_string())
        .ok_or_else(|| anyhow!("chapter content not found for {chapter_url}"))?;
    Ok((title, content))
}

impl MedabcSession {
    pub(crate) fn new(book_id: &str) -> Result<Self> {
        let numeric_id = medabc_numeric_id(book_id)
            .ok_or_else(|| anyhow!("invalid medabc book id: {book_id}"))?;
        Ok(Self {
            client: build_client()?,
            book_url: format!("{MEDABC_MOBILE_BASE}/novel/{numeric_id}/"),
            request_gap: REQUEST_INTERVAL,
            last_request_at: Mutex::new(None),
        })
    }

    pub(crate) fn prewarm_directory(&self) -> Result<()> {
        self.fetch_html_with_gap(&self.book_url, Some(MOBILE_REFERER), PREWARM_INTERVAL)
            .map(|_| ())
    }

    pub(crate) fn fetch_chapter_with_retry(&self, chapter_url: &str) -> Result<(String, String)> {
        let mut last_error = None;

        for (attempt_idx, backoff) in RETRY_BACKOFFS.iter().enumerate() {
            if attempt_idx == 0 {
                self.prewarm_directory().with_context(|| {
                    format!("prewarm directory failed before chapter request: {chapter_url}")
                })?;
            } else {
                self.sleep_between_attempts(*backoff);
                self.prewarm_directory().with_context(|| {
                    format!("prewarm directory failed before retry: {chapter_url}")
                })?;
            }

            match self.fetch_chapter_once(chapter_url) {
                Ok(chapter) => return Ok(chapter),
                Err(err) => last_error = Some(err),
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("medabc chapter request failed: {chapter_url}")))
    }

    fn fetch_chapter_once(&self, chapter_url: &str) -> Result<(String, String)> {
        let html = self.fetch_html_with_gap(chapter_url, Some(&self.book_url), self.request_gap)?;
        let title = extract_capture(&html, re_chapter_name())
            .ok_or_else(|| anyhow!("chapter title not found for {chapter_url}"))?;
        let content = re_chapter_content()
            .captures(&html)
            .and_then(|caps| caps.get(1))
            .map(|m| re_notice().replace_all(m.as_str(), "").to_string())
            .ok_or_else(|| anyhow!("chapter content not found for {chapter_url}"))?;
        Ok((title, content))
    }

    fn fetch_html_with_gap(
        &self,
        url: &str,
        referer: Option<&str>,
        min_gap: Duration,
    ) -> Result<String> {
        self.throttle(min_gap);
        fetch_html(&self.client, url, referer)
    }

    fn throttle(&self, min_gap: Duration) {
        let mut last_request_at = self
            .last_request_at
            .lock()
            .expect("medabc session throttle mutex poisoned");
        if let Some(last_request) = *last_request_at {
            let elapsed = last_request.elapsed();
            if elapsed < min_gap {
                std::thread::sleep(min_gap - elapsed);
            }
        }
        *last_request_at = Some(Instant::now());
    }

    fn sleep_between_attempts(&self, backoff: Duration) {
        std::thread::sleep(backoff);
        let mut last_request_at = self
            .last_request_at
            .lock()
            .expect("medabc session throttle mutex poisoned");
        *last_request_at = None;
    }
}

fn fetch_html(client: &Client, url: &str, referer: Option<&str>) -> Result<String> {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(MOBILE_UA));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static(
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
        ),
    );
    headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("zh-CN,zh;q=0.9"),
    );
    headers.insert(
        REFERER,
        HeaderValue::from_str(referer.unwrap_or(MOBILE_REFERER))
            .unwrap_or_else(|_| HeaderValue::from_static(MOBILE_REFERER)),
    );

    let resp = client
        .get(url)
        .headers(headers)
        .send()
        .with_context(|| format!("request failed: {url}"))?;
    let resp = resp
        .error_for_status()
        .with_context(|| format!("request returned error status: {url}"))?;
    resp.text().with_context(|| format!("read body failed: {url}"))
}

fn normalize_chapter_url(book_id: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    if href.starts_with('/') {
        return format!("{MEDABC_MOBILE_BASE}{href}");
    }
    format!("{MEDABC_MOBILE_BASE}/novel/{book_id}/{href}")
}

fn extract_capture(html: &str, re: &Regex) -> Option<String> {
    re.captures(html)
        .and_then(|caps| caps.get(1))
        .map(|m| html_unescape(m.as_str()).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_meta_property(html: &str, property: &str) -> Option<String> {
    let pattern = format!(
        r#"<meta property="{}" content="([^"]+)""#,
        regex::escape(property)
    );
    let re = Regex::new(&pattern).ok()?;
    extract_capture(html, &re)
}

fn html_unescape(input: &str) -> String {
    input
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::{html_unescape, normalize_chapter_url, normalize_medabc_book_id};

    #[test]
    fn normalize_medabc_url_to_prefixed_id() {
        assert_eq!(
            normalize_medabc_book_id("https://m.medabc.com.cn/novel/202848/"),
            Some("medabc_202848".to_string())
        );
        assert_eq!(
            normalize_medabc_book_id("https://www.medabc.com.cn/novel/202848.html"),
            Some("medabc_202848".to_string())
        );
    }

    #[test]
    fn normalize_relative_chapter_url() {
        assert_eq!(
            normalize_chapter_url("202848", "416808.html"),
            "https://m.medabc.com.cn/novel/202848/416808.html"
        );
    }

    #[test]
    fn unescape_basic_html_entities() {
        assert_eq!(html_unescape("A&amp;B&nbsp;&lt;x&gt;"), "A&B <x>");
    }
}
