use super::{ACCESS_CHALLENGE, Fetch, Markup, SearchError, query_value, search_html};
use html5ever::{ParseOpts, parse_document, tendril::TendrilSink, tree_builder::TreeBuilderOpts};
use reqwest::Url;
use scraper::{Html, HtmlTreeSink, Selector};
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.google.com/search";
pub(super) const QUERY_PARAMS: &[(&str, &str)] = &[("hl", "en"), ("ie", "utf8"), ("oe", "utf8")];
const JAVASCRIPT_RETRY_PATH: &str = "/httpservice/retry/enablejs";

const MARKUP: Markup = Markup {
    cards: "#search :is(.g, .tF2Cxc), div.zMzFAb:has(a.fuLhoc[href])",
    link: ":scope.zMzFAb a.fuLhoc[href], :scope:not(.zMzFAb) a[href]:has(h3)",
    title: ":scope.zMzFAb span.CVA68e, :scope:not(.zMzFAb) a[href] h3",
    snippet: ":scope.zMzFAb span.FrIlee > span.fYyStc:not(.YVIcad), :scope:not(.zMzFAb) :is(.VwiC3b, .IsZvec)",
    challenge: "#captcha-form, form[action^='/sorry'], form[action^='https://consent.google.com/'], form[action^='https://www.google.com/sorry']",
    empty: "#topstuff",
    empty_text: "did not match any documents",
};

pub(super) fn is_challenge_redirect(location: &Fetch) -> bool {
    Url::parse(location.url()).is_ok_and(|url| is_challenge_url(&url))
}

fn is_challenge_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    match url.host_str() {
        Some("consent.google.com" | "sorry.google.com") => true,
        Some("www.google.com") => {
            matches!(url.path(), "/sorry" | JAVASCRIPT_RETRY_PATH)
                || url.path().starts_with("/sorry/")
        }
        _ => false,
    }
}

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, SearchError> {
    let page = parse_page(search_html(body)?);
    let challenge = challenge(&page);
    if challenge == Some(Challenge::Active) {
        return Err(SearchError::Stop(ACCESS_CHALLENGE));
    }
    let results = MARKUP.parse_results(&page, destination);
    // A rendered results page can retain the retry marker as inert fallback
    // markup. Require an actual result destination before treating it as stale.
    if challenge == Some(Challenge::NoscriptRetry)
        && !results.as_ref().is_ok_and(|results| !results.is_empty())
    {
        return Err(SearchError::Stop(ACCESS_CHALLENGE));
    }
    results
}

fn destination(href: &str) -> Option<Cow<'_, str>> {
    let candidate = match href.split(['?', '#']).next()? {
        "/url" | "//www.google.com/url" | "https://www.google.com/url" => query_value(href, "url")
            .or_else(|| query_value(href, "q"))
            .map(Cow::Owned),
        _ => Some(Cow::Borrowed(href)),
    }?;
    // Link text and breadcrumbs are display data. Opaque tokens, nested
    // wrappers and verification links yield no destination.
    let fetch = Fetch::parse(candidate.split('#').next()?).ok()?;
    let url = Url::parse(fetch.url()).ok()?;
    if is_challenge_url(&url)
        || (matches!(url.host_str(), Some("google.com" | "www.google.com")) && url.path() == "/url")
    {
        return None;
    }
    Some(candidate)
}

pub(super) fn has_active_challenge(body: &[u8]) -> bool {
    challenge(&parse_page(&String::from_utf8_lossy(body))) == Some(Challenge::Active)
}

pub(super) fn prefix_has_challenge(body: &[u8]) -> bool {
    // The capture limit can split a UTF-8 character after an intact marker.
    challenge(&parse_page(&String::from_utf8_lossy(body))).is_some()
}

fn parse_page(body: &str) -> Html {
    // Google puts the refresh inside noscript. Parse it as markup for a
    // client without scripting so comments and quoted text remain inert.
    let options = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    parse_document(HtmlTreeSink::new(Html::new_document()), options).one(body)
}

#[derive(PartialEq, Eq)]
enum Challenge {
    Active,
    NoscriptRetry,
}

fn challenge(page: &Html) -> Option<Challenge> {
    let headings = Selector::parse(":is(title, h1):not(#search *, template *, noscript *)")
        .expect("fixed challenge heading selector");
    if MARKUP.has_challenge(page)
        || page.select(&headings).any(|heading| {
            heading
                .text()
                .collect::<String>()
                .trim()
                .eq_ignore_ascii_case("Verifying your request")
        })
    {
        return Some(Challenge::Active);
    }
    let refresh = Selector::parse("meta[http-equiv='refresh' i]:not(template *)")
        .expect("fixed refresh selector");
    let mut retry = None;
    for meta in page.select(&refresh) {
        if let Some(url) = meta.attr("content").and_then(challenge_refresh_url) {
            let in_noscript = meta
                .ancestors()
                .filter_map(scraper::ElementRef::wrap)
                .any(|parent| parent.value().name() == "noscript");
            if !in_noscript || url.path() != JAVASCRIPT_RETRY_PATH {
                return Some(Challenge::Active);
            }
            retry = Some(Challenge::NoscriptRetry);
        }
    }
    retry
}

fn challenge_refresh_url(content: &str) -> Option<Url> {
    let (delay, directive) = content.split_once([';', ','])?;
    if !delay
        .trim()
        .parse::<f64>()
        .is_ok_and(|n| n.is_finite() && n >= 0.0)
    {
        return None;
    }
    let target = directive
        .split_once('=')
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("url"))
        .map_or(directive, |(_, target)| target)
        .trim()
        .trim_matches(['\'', '"']);
    Url::parse(ENDPOINT)
        .expect("fixed Google endpoint")
        .join(target)
        .ok()
        .filter(is_challenge_url)
}
