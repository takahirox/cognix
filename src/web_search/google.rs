use super::{ACCESS_CHALLENGE, Fetch, Markup, SearchError, search_html};
use html5ever::{ParseOpts, parse_document, tendril::TendrilSink, tree_builder::TreeBuilderOpts};
use reqwest::Url;
use scraper::{Html, HtmlTreeSink, Selector};
use serde_json::{Value, json};
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.google.com/search";
pub(super) const QUERY_PARAMS: &[(&str, &str)] = &[("hl", "en"), ("ie", "utf8"), ("oe", "utf8")];
const JAVASCRIPT_RETRY_PATH: &str = "/httpservice/retry/enablejs";
const ORIGIN: &str = "https://www.google.com";

const MARKUP: Markup = Markup {
    cards: ":is(#search :is(.g, .tF2Cxc):has(a h3), div.zMzFAb:has(a.fuLhoc):has(span.CVA68e), #main div.Gx5Zad.xpd:has(> .sHTlR > a > .rdSCGb > .pQyidf > h3.zBAuLc)):not(noscript *, template *)",
    link: ":scope.zMzFAb a.fuLhoc[href], :scope.Gx5Zad > .sHTlR > a[href]:has(> .rdSCGb > .pQyidf > h3.zBAuLc), :scope:not(.zMzFAb, .Gx5Zad) a[href]:has(h3)",
    title: ":scope.zMzFAb span.CVA68e, :scope.Gx5Zad > .sHTlR > a[href] > .rdSCGb > .pQyidf > h3.zBAuLc, :scope:not(.zMzFAb, .Gx5Zad) a[href] h3",
    snippet: ":scope.zMzFAb span.FrIlee > span.fYyStc:not(.YVIcad), :scope:not(.zMzFAb) :is(.VwiC3b, .IsZvec)",
    challenge: ":is(#captcha-form, form[action^='/sorry'], form[action^='https://consent.google.com/'], form[action^='https://www.google.com/sorry']):not(template *, noscript *)",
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

pub(super) fn parse(body: &[u8]) -> (Result<Vec<Value>, SearchError>, Value) {
    let page = Page::read(&String::from_utf8_lossy(body));
    let results = if page.verification() {
        Err(SearchError::Stop(ACCESS_CHALLENGE))
    } else {
        search_html(body).and_then(|_| MARKUP.parse_results(&page.html, destination))
    };
    (results, page.summary())
}

fn destination(href: &str) -> Option<Cow<'_, str>> {
    let Some((path, query)) = href.split_once('?') else {
        return direct_destination(href).then_some(Cow::Borrowed(href));
    };
    let wrapper = match path {
        "/url" => format!("{ORIGIN}{href}"),
        "//www.google.com/url" | "//www.google.com:443/url" => format!("https:{href}"),
        "https://www.google.com/url" | "https://www.google.com:443/url" => href.to_owned(),
        _ => return direct_destination(href).then_some(Cow::Borrowed(href)),
    };
    let fetch = Fetch::parse(&wrapper).ok()?;
    if fetch.origin() != ORIGIN || fetch.endpoint() != "https://www.google.com/url" {
        return None;
    }
    // Reject malformed percent escapes before the form decoder can accept them
    // literally. Keep the original query intact for an opaque result.
    if query.match_indices('%').any(|(i, _)| {
        !query
            .as_bytes()
            .get(i + 1..i + 3)
            .is_some_and(|escape| escape.iter().all(u8::is_ascii_hexdigit))
    }) {
        return None;
    }
    let url = Url::parse(fetch.url()).ok()?;
    let mut target = None;
    let mut action = None;
    let mut signature = None;
    let mut result_id = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "q" | "url" if target.is_none() => target = Some((key, value)),
            "sa" if action.is_none() => action = Some(value),
            "usg" if signature.is_none() => signature = Some(value),
            "ved" if result_id.is_none() => result_id = Some(value),
            "q" | "url" | "sa" | "usg" | "ved" => return None,
            _ => {}
        }
    }
    let (key, target) = target?;
    if direct_destination(&target) {
        return Some(Cow::Owned(target.into_owned()));
    }
    // The opaque form is accompanied by the result-link fields observed in
    // Google's organic cards. This only checks their syntax.
    (key == "q"
        && opaque_field(&target)
        && action.as_deref() == Some("U")
        && signature.as_deref().is_some_and(opaque_field)
        && result_id.as_deref().is_some_and(opaque_field))
    .then(|| Cow::Owned(fetch.url().to_owned()))
}

fn opaque_field(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn direct_destination(candidate: &str) -> bool {
    let Ok(fetch) = Fetch::parse(candidate.split('#').next().unwrap_or_default()) else {
        return false;
    };
    let Ok(url) = Url::parse(fetch.url()) else {
        return false;
    };
    let google_wrapper =
        matches!(url.host_str(), Some("google.com" | "www.google.com")) && url.path() == "/url";
    !(google_wrapper || is_challenge_url(&url))
}

pub(super) fn verification_summary(body: &[u8]) -> Option<Value> {
    let page = Page::read(&String::from_utf8_lossy(body));
    page.verification().then(|| page.summary())
}

pub(super) fn prefix_has_challenge(body: &[u8]) -> bool {
    // The capture limit can split a UTF-8 character after an intact marker.
    Page::read(&String::from_utf8_lossy(body)).verification()
}

struct Page {
    html: Html,
    organic_cards: usize,
    active_verification: bool,
    noscript_retry: bool,
}

impl Page {
    fn read(text: &str) -> Self {
        let html = parse_page(text);
        let cards = Selector::parse(MARKUP.cards).expect("fixed organic card selector");
        let organic_cards = html.select(&cards).count();
        let (active_verification, noscript_retry) = challenge(&html);
        Self {
            html,
            organic_cards,
            active_verification,
            noscript_retry,
        }
    }

    fn verification(&self) -> bool {
        self.active_verification || (self.noscript_retry && self.organic_cards == 0)
    }

    fn summary(&self) -> Value {
        let classification = if self.verification() {
            "verification"
        } else if self.organic_cards > 0 {
            "organic_results"
        } else {
            "unknown"
        };
        json!({
            "classification": classification,
            "organic_cards": self.organic_cards,
            "active_verification": self.active_verification,
            "noscript_retry": self.noscript_retry,
        })
    }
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

fn challenge(page: &Html) -> (bool, bool) {
    let headings = Selector::parse(":is(title, h1):not(#search *, template *, noscript *)")
        .expect("fixed challenge heading selector");
    let mut active = MARKUP.has_challenge(page)
        || page.select(&headings).any(|heading| {
            heading
                .text()
                .collect::<String>()
                .trim()
                .eq_ignore_ascii_case("Verifying your request")
        });
    let refresh = Selector::parse("meta[http-equiv='refresh' i]:not(template *)")
        .expect("fixed refresh selector");
    let mut retry = false;
    for meta in page.select(&refresh) {
        if let Some(url) = meta.attr("content").and_then(challenge_refresh_url) {
            let in_noscript = meta
                .ancestors()
                .filter_map(scraper::ElementRef::wrap)
                .any(|parent| parent.value().name() == "noscript");
            if !in_noscript || url.path() != JAVASCRIPT_RETRY_PATH {
                active = true;
            } else {
                retry = true;
            }
        }
    }
    (active, retry)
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

#[cfg(test)]
mod tests {
    use super::destination;

    #[test]
    fn opaque_wrappers_require_the_google_https_result_path_and_unambiguous_fields() {
        let query = "q=synthetic-target&sa=U&usg=synthetic-signature&ved=synthetic-result";
        for path in [
            "/url",
            "//www.google.com/url",
            "https://www.google.com:443/url",
        ] {
            assert_eq!(
                destination(&format!("{path}?{query}")).as_deref(),
                Some(format!("https://www.google.com/url?{query}").as_str())
            );
        }
        for link in [
            format!("http://www.google.com/url?{query}"),
            format!("https://www.google.com:444/url?{query}"),
            format!("https://user@www.google.com/url?{query}"),
            format!("https://google.com/url?{query}"),
            format!("/other?{query}"),
            format!("/url?{query}#fragment"),
            format!("/url?{query}&q=other"),
            format!("/url?{query}&url=https://docs.example.invalid/"),
            "/url?q=synthetic-target&sa=U".into(),
            "/url?q=synthetic-target%&sa=U&usg=signature&ved=result".into(),
            "/url?q=https%3A%2F%2Fwww.google.com%2Fsorry%2Findex&sa=U&usg=signature&ved=result"
                .into(),
        ] {
            assert!(destination(&link).is_none(), "{link}");
        }
        // An ordinary external URL can itself have a path named /url. Do not
        // interpret its parameters as Google's result wrapper.
        let external = "https://www.google.com.example.invalid/url?q=https://docs.example.invalid/";
        assert_eq!(destination(external).as_deref(), Some(external));
    }
}
