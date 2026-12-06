/// The rendered parts of one email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub html: String,
    pub text: String,
}

/// Everything in these templates is translated text with user data (names)
/// filled in, so it is escaped before it goes into HTML.
pub fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

pub struct LinkEmail<'a> {
    pub url: &'a str,
    pub greeting: &'a str,
    pub body: &'a str,
    pub cta: &'a str,
    pub expiry: &'a str,
    pub ignore: &'a str,
}

/// Verification and password-reset emails share this layout.
pub fn link_email(e: &LinkEmail<'_>) -> Rendered {
    let text = format!(
        "{}\n\n{}\n{}\n\n{}\n\n{}",
        e.greeting, e.body, e.url, e.expiry, e.ignore
    );
    let html = format!(
        "\n    <p>{}</p>\n    <p>{}</p>\n    <p><a href=\"{}\">{}</a></p>\n    <p>{}</p>\n    <p style=\"color:#888\">{}</p>\n  ",
        escape_html(e.greeting),
        escape_html(e.body),
        escape_html(e.url),
        escape_html(e.cta),
        escape_html(e.expiry),
        escape_html(e.ignore),
    );
    Rendered { html, text }
}

/// The campaign body is already sanitized HTML written by an editor.
pub fn campaign_email(body_html: &str, body_text: &str) -> Rendered {
    Rendered {
        html: format!(
            "\n    <div style=\"max-width:600px;margin:0 auto;font-family:sans-serif\">\n      {body_html}\n    </div>\n  "
        ),
        text: body_text.to_owned(),
    }
}

pub fn newsletter_confirmation(greeting: &str, body: &str) -> Rendered {
    Rendered {
        html: format!(
            "\n    <p>{}</p>\n    <p>{}</p>\n  ",
            escape_html(greeting),
            escape_html(body)
        ),
        text: format!("{greeting}\n\n{body}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_user_data_in_html_but_not_in_text() {
        let rendered = link_email(&LinkEmail {
            url: "https://x.test/verify?token=a&b",
            greeting: "Hi <b>Ann</b>,",
            body: "Body",
            cta: "Verify",
            expiry: "Soon",
            ignore: "Ignore",
        });
        assert!(rendered.html.contains("Hi &lt;b&gt;Ann&lt;/b&gt;,"));
        assert!(
            rendered
                .html
                .contains("href=\"https://x.test/verify?token=a&amp;b\"")
        );
        assert!(
            rendered
                .text
                .starts_with("Hi <b>Ann</b>,\n\nBody\nhttps://x.test/verify?token=a&b")
        );
    }

    #[test]
    fn wraps_campaign_bodies() {
        let rendered = campaign_email("<p>Hello</p>", "Hello");
        assert!(rendered.html.contains("max-width:600px"));
        assert!(rendered.html.contains("<p>Hello</p>"));
        assert_eq!(rendered.text, "Hello");
    }
}
