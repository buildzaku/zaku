pub use cookie_store::Cookie;

use cookie_store::{CookieStore as CookieJar, RawCookie};
use gpui::{Context, EventEmitter};
use std::{cmp::Reverse, convert::Infallible};
use url::Url;

pub enum CookieStoreEvent {
    CookiesChanged,
}

#[derive(Default)]
pub struct CookieStore {
    cookie_jar: CookieJar,
}

impl CookieStore {
    pub fn cookies(&self) -> impl Iterator<Item = &Cookie<'static>> {
        self.cookie_jar.iter_unexpired()
    }

    pub fn set_cookies(&mut self, cookies: Vec<Cookie<'static>>, cx: &mut Context<Self>) {
        let Ok(cookie_jar) =
            CookieJar::from_cookies(cookies.into_iter().map(Ok::<_, Infallible>), false);
        self.cookie_jar = cookie_jar;
        cx.emit(CookieStoreEvent::CookiesChanged);
    }

    pub fn request_cookies(&self, url: &Url) -> impl Iterator<Item = (&str, &str)> {
        let mut cookies = self.cookie_jar.matches(url);
        // Longer paths first, then creation order, per RFC 6265 §5.4.
        cookies.sort_by_key(|cookie| Reverse(cookie.path.len()));
        cookies
            .into_iter()
            .map(|cookie| (cookie.name(), cookie.value()))
    }

    pub fn store_response_cookies(
        &mut self,
        set_cookie_headers: impl IntoIterator<Item: AsRef<str>>,
        url: &Url,
        cx: &mut Context<Self>,
    ) {
        let mut cookies_changed = false;
        for set_cookie_header in set_cookie_headers {
            let mut cookie = match RawCookie::parse(set_cookie_header.as_ref()) {
                Ok(cookie) => cookie,
                Err(error) => {
                    log::debug!("Failed to parse cookie: {error}");
                    continue;
                }
            };

            // Public suffix domains are rejected unless they are the request host, per RFC 6265 §5.3.
            if let Some(domain) = cookie.domain().map(str::to_ascii_lowercase)
                && psl::suffix(domain.as_bytes())
                    .is_some_and(|suffix| suffix.is_known() && suffix == domain.as_str())
            {
                if url.host_str() == Some(domain.as_str()) {
                    cookie.unset_domain();
                } else {
                    log::debug!("Rejected cookie with public suffix domain {domain}");
                    continue;
                }
            }

            match self.cookie_jar.insert_raw(&cookie, url) {
                Ok(_) => cookies_changed = true,
                Err(error) => log::debug!("Failed to store cookie: {error}"),
            }
        }

        if cookies_changed {
            cx.emit(CookieStoreEvent::CookiesChanged);
        }
    }
}

impl EventEmitter<CookieStoreEvent> for CookieStore {}
