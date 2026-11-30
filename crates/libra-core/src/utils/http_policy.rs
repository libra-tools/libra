//! Shared HTTP redirect policy helpers.

/// Build a `reqwest` redirect policy that refuses HTTPS-to-HTTP downgrades and
/// caps redirect chains at 10 hops.
#[doc(hidden)]
pub fn no_downgrade_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let downgraded = attempt.url().scheme() == "http"
            && attempt
                .previous()
                .last()
                .is_some_and(|previous| previous.scheme() == "https");
        if downgraded {
            attempt.error("refusing an https->http downgrade redirect")
        } else if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    })
}
