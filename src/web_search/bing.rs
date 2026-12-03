use super::{Markup, SearchError, query_value};
use base64::{
    Engine as _,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.bing.com/search";

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, SearchError> {
    Markup {
        cards: "#b_results > li.b_algo",
        link: "h2 a",
        title: "h2 a",
        snippet: ".b_caption p, p.b_lineclamp2, p.b_lineclamp3",
        challenge: "#b_captcha, #b_captcha_container, form[action^='/challenge']",
        empty: "#b_results .b_no",
        empty_text: "no results",
    }
    .parse(body, |href| match href.split(['?', '#']).next()? {
        "/ck/a" | "//www.bing.com/ck/a" | "https://www.bing.com/ck/a" => {
            let target = query_value(href, "u")?;
            let encoded = target.strip_prefix("a1")?;
            let decoded = URL_SAFE_NO_PAD
                .decode(encoded)
                .or_else(|_| URL_SAFE.decode(encoded))
                .ok()?;
            String::from_utf8(decoded).ok().map(Cow::Owned)
        }
        _ => Some(Cow::Borrowed(href)),
    })
}
