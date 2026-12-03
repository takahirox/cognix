use super::{Markup, SearchError, query_value};
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://html.duckduckgo.com/html/";

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, SearchError> {
    Markup {
        cards: "#links .result:not(.result--ad, .result--no-result)",
        link: "a.result__a",
        title: "a.result__a",
        snippet: ".result__snippet",
        challenge: "#challenge-form, #anomaly-modal, form[action*='/anomaly.js']",
        empty: "#links :is(.result--no-result, .no-results)",
        empty_text: "No results",
    }
    .parse(body, |href| match href.split(['?', '#']).next()? {
        "/l/"
        | "//duckduckgo.com/l/"
        | "https://duckduckgo.com/l/"
        | "//html.duckduckgo.com/l/"
        | "https://html.duckduckgo.com/l/" => query_value(href, "uddg").map(Cow::Owned),
        _ => Some(Cow::Borrowed(href)),
    })
}
