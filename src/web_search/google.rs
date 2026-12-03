use super::{ACCESS_CHALLENGE, Fetch, Markup, SearchError, query_value, search_html};
use html5ever::{ParseOpts, parse_document, tendril::TendrilSink, tree_builder::TreeBuilderOpts};
use reqwest::Url;
use scraper::{Html, HtmlTreeSink, Selector};
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.google.com/search";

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
            matches!(url.path(), "/sorry" | "/httpservice/retry/enablejs")
                || url.path().starts_with("/sorry/")
        }
        _ => false,
    }
}

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, SearchError> {
    // Google puts the refresh inside noscript. Parse it as markup for a
    // client without scripting so comments and quoted text remain inert.
    let options = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let page =
        parse_document(HtmlTreeSink::new(Html::new_document()), options).one(search_html(body)?);
    let refresh = Selector::parse("meta[http-equiv='refresh' i]:not(template *)")
        .expect("fixed refresh selector");
    if page
        .select(&refresh)
        .filter_map(|meta| meta.attr("content"))
        .any(is_challenge_refresh)
    {
        return Err(SearchError::Stop(ACCESS_CHALLENGE));
    }
    Markup {
        cards: "#search :is(.g, .tF2Cxc)",
        link: "a:has(h3)",
        title: "a h3",
        snippet: ".VwiC3b, .IsZvec",
        challenge: "#captcha-form, form[action^='/sorry/'], form[action^='https://consent.google.com/']",
        empty: "#topstuff",
        empty_text: "did not match any documents",
    }
    .parse_page(&page, |href| match href.split(['?', '#']).next()? {
        "/url" | "//www.google.com/url" | "https://www.google.com/url" => {
            query_value(href, "url").or_else(|| query_value(href, "q")).map(Cow::Owned)
        }
        _ => Some(Cow::Borrowed(href)),
    })
}

fn is_challenge_refresh(content: &str) -> bool {
    let Some((delay, directive)) = content.split_once([';', ',']) else {
        return false;
    };
    if !delay
        .trim()
        .parse::<f64>()
        .is_ok_and(|n| n.is_finite() && n >= 0.0)
    {
        return false;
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
        .is_ok_and(|url| is_challenge_url(&url))
}
