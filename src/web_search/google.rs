use super::{ACCESS_CHALLENGE, Fetch, Markup, SearchError, query_value, search_html};
use html5ever::{ParseOpts, parse_document, tendril::TendrilSink, tree_builder::TreeBuilderOpts};
use reqwest::Url;
use scraper::{Html, HtmlTreeSink, Selector};
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.google.com/search";
pub(super) const QUERY_PARAMS: &[(&str, &str)] = &[("hl", "en"), ("ie", "utf8"), ("oe", "utf8")];

const MARKUP: Markup = Markup {
    cards: "#search :is(.g, .tF2Cxc), div.zMzFAb:has(a.fuLhoc[href])",
    link: ":scope.zMzFAb a.fuLhoc[href], :scope:not(.zMzFAb) a[href]:has(h3)",
    title: ":scope.zMzFAb span.CVA68e, :scope:not(.zMzFAb) a[href] h3",
    snippet: ":scope.zMzFAb span.FrIlee > span.fYyStc:not(.YVIcad), :scope:not(.zMzFAb) :is(.VwiC3b, .IsZvec)",
    challenge: "#captcha-form, form[action^='/sorry/'], form[action^='https://consent.google.com/']",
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
            matches!(url.path(), "/sorry" | "/httpservice/retry/enablejs")
                || url.path().starts_with("/sorry/")
        }
        _ => false,
    }
}

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, SearchError> {
    let page = parse_page(search_html(body)?);
    if has_challenge(&page) {
        return Err(SearchError::Stop(ACCESS_CHALLENGE));
    }
    MARKUP.parse_results(&page, |href| match href.split(['?', '#']).next()? {
        "/url" | "//www.google.com/url" | "https://www.google.com/url" => query_value(href, "url")
            .or_else(|| query_value(href, "q"))
            .map(Cow::Owned),
        _ => Some(Cow::Borrowed(href)),
    })
}

pub(super) fn prefix_has_challenge(body: &[u8]) -> bool {
    // The capture limit can split a UTF-8 character after an intact marker.
    has_challenge(&parse_page(&String::from_utf8_lossy(body)))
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

fn has_challenge(page: &Html) -> bool {
    let refresh = Selector::parse("meta[http-equiv='refresh' i]:not(template *)")
        .expect("fixed refresh selector");
    MARKUP.has_challenge(page)
        || page
            .select(&refresh)
            .filter_map(|meta| meta.attr("content"))
            .any(is_challenge_refresh)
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
