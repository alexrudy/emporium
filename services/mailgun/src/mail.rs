//! Provides types for working with email addresses and email messages.

use std::{
    fmt::{self, Write as _},
    str::FromStr,
};

use serde::{Deserialize, Serialize};

/// Represents an email address with an optional name and email address.
///
/// The fields are public, so an address can be built without going through
/// [`FromStr`]. [`Display`](fmt::Display) quotes the name when it needs to, and
/// replaces line breaks and other control characters in it. It does not check
/// `email`. Serializing the address, which is how a message is sent, checks
/// `email` and returns an error if it is not a plausible single address.
#[derive(Debug, Clone)]
pub struct EmailAddress {
    /// Friendly name for the email address.
    pub name: Option<String>,

    /// Email address.
    pub email: String,
}

impl fmt::Display for EmailAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name.as_deref().map(replace_control_chars) {
            Some(name) if !name.trim().is_empty() => {
                write_name(f, &name)?;
                write!(f, " <{}>", self.email)
            }
            _ => f.write_str(&self.email),
        }
    }
}

impl Serialize for EmailAddress {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        validate_email(&self.email).map_err(<S::Error as serde::ser::Error>::custom)?;
        serializer.serialize_str(&self.to_string())
    }
}

/// Error parsing an email address, or checking one before it is sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ParseEmailError {
    /// The address is empty.
    #[error("email address is empty")]
    Empty,

    /// The address has no `@`.
    #[error("email address {address:?} has no '@'")]
    MissingAtSign {
        /// The address that was rejected.
        address: String,
    },

    /// The address has more than one `@`.
    #[error("email address {address:?} has more than one '@'")]
    TooManyAtSigns {
        /// The address that was rejected.
        address: String,
    },

    /// The part before the `@` is empty.
    #[error("email address {address:?} has an empty local part")]
    EmptyLocalPart {
        /// The address that was rejected.
        address: String,
    },

    /// The part after the `@` is empty.
    #[error("email address {address:?} has an empty domain")]
    EmptyDomain {
        /// The address that was rejected.
        address: String,
    },

    /// The address contains a character that is not allowed in an address.
    #[error("email address {address:?} contains the character {character:?}, which is not allowed")]
    InvalidCharacter {
        /// The address that was rejected.
        address: String,
        /// The first character that is not allowed.
        character: char,
    },

    /// A name is present, but the address is not in angle brackets.
    #[error("a name must be followed by the address in angle brackets: {input:?}")]
    MissingAngleBrackets {
        /// The input that was rejected.
        input: String,
    },

    /// There is a `<` or `>` without its partner, or text after the address.
    #[error("unbalanced angle brackets in {input:?}")]
    UnbalancedAngleBrackets {
        /// The input that was rejected.
        input: String,
    },

    /// The name has a quote that is not closed.
    #[error("name has an unbalanced quote: {name:?}")]
    UnbalancedQuote {
        /// The name that was rejected.
        name: String,
    },

    /// The name contains a character that is not allowed in a name.
    #[error("name contains the character {character:?}, which is not allowed")]
    InvalidNameCharacter {
        /// The first character that is not allowed.
        character: char,
    },

    /// A quoted name has text after its closing quote.
    #[error("unexpected text after a quoted name: {name:?}")]
    MalformedName {
        /// The name that was rejected.
        name: String,
    },
}

impl FromStr for EmailAddress {
    type Err = ParseEmailError;

    /// Parses `addr`, `<addr>`, `Name <addr>`, or `"Quoted, \"Name\"" <addr>`.
    ///
    /// A name must be followed by the address in angle brackets. An unquoted
    /// name may contain a comma, but not `@`, `<` or `>`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Err(ParseEmailError::Empty);
        }

        let Some(inner) = s.strip_suffix('>') else {
            if s.contains(['<', '>']) {
                return Err(ParseEmailError::UnbalancedAngleBrackets {
                    input: s.to_string(),
                });
            }
            if s.contains(char::is_whitespace) {
                return Err(ParseEmailError::MissingAngleBrackets {
                    input: s.to_string(),
                });
            }
            validate_email(s)?;
            return Ok(Self {
                name: None,
                email: s.to_string(),
            });
        };

        let (name, email) =
            inner
                .rsplit_once('<')
                .ok_or_else(|| ParseEmailError::UnbalancedAngleBrackets {
                    input: s.to_string(),
                })?;
        validate_email(email)?;
        Ok(Self {
            name: parse_name(name.trim())?,
            email: email.to_string(),
        })
    }
}

impl<'de> Deserialize<'de> for EmailAddress {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct EmailVisitor;

        impl<'de> serde::de::Visitor<'de> for EmailVisitor {
            type Value = EmailAddress;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an email address")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                EmailAddress::from_str(v).map_err(|e| serde::de::Error::custom(e))
            }
        }

        deserializer.deserialize_str(EmailVisitor)
    }
}

/// Characters that separate addresses in a header, or that have a special
/// meaning there. None of them may appear in an address.
const RESERVED_ADDRESS_CHARS: &[char] = &[',', ';', ':', '"', '(', ')', '\\', '<', '>'];

/// Checks that `address` is a plausible single address.
///
/// This is a sanity check, not a full RFC 5322 parser. It refuses anything
/// that could split a header or start a second recipient, but it accepts some
/// strings that are not valid addresses. Quoted local parts are deliberately
/// not supported.
fn validate_email(address: &str) -> Result<(), ParseEmailError> {
    if address.is_empty() {
        return Err(ParseEmailError::Empty);
    }

    if let Some(character) = address
        .chars()
        .find(|&c| c.is_whitespace() || c.is_control() || RESERVED_ADDRESS_CHARS.contains(&c))
    {
        return Err(ParseEmailError::InvalidCharacter {
            address: address.to_string(),
            character,
        });
    }

    let Some((local, domain)) = address.split_once('@') else {
        return Err(ParseEmailError::MissingAtSign {
            address: address.to_string(),
        });
    };
    if domain.contains('@') {
        return Err(ParseEmailError::TooManyAtSigns {
            address: address.to_string(),
        });
    }
    if local.is_empty() {
        return Err(ParseEmailError::EmptyLocalPart {
            address: address.to_string(),
        });
    }
    if domain.is_empty() {
        return Err(ParseEmailError::EmptyDomain {
            address: address.to_string(),
        });
    }
    Ok(())
}

/// Parses the name part of an address, which is the text before `<`.
///
/// Returns `None` if the name is empty or only whitespace, so that a name
/// that is blank in the output is blank when it is read back.
fn parse_name(part: &str) -> Result<Option<String>, ParseEmailError> {
    let name = if part.starts_with('"') {
        parse_quoted_name(part)?
    } else {
        parse_unquoted_name(part)?
    };
    Ok(if name.trim().is_empty() {
        None
    } else {
        Some(name)
    })
}

/// Parses a quoted name, unescaping `\"` and `\\`. `part` starts with the
/// opening quote.
fn parse_quoted_name(part: &str) -> Result<String, ParseEmailError> {
    let unbalanced = || ParseEmailError::UnbalancedQuote {
        name: part.to_string(),
    };

    let mut chars = part.chars();
    chars.next(); // the opening quote

    let mut name = String::new();
    loop {
        match chars.next().ok_or_else(unbalanced)? {
            '"' => break,
            '\\' => {
                let escaped = chars.next().ok_or_else(unbalanced)?;
                check_name_char(escaped)?;
                name.push(escaped);
            }
            c => {
                check_name_char(c)?;
                name.push(c);
            }
        }
    }

    if !chars.as_str().is_empty() {
        return Err(ParseEmailError::MalformedName {
            name: part.to_string(),
        });
    }
    Ok(name)
}

/// Parses an unquoted name. It may contain a comma, since an address is
/// always single here, but not `@`, `<` or `>`, and its quotes must balance.
fn parse_unquoted_name(part: &str) -> Result<String, ParseEmailError> {
    for c in part.chars() {
        if matches!(c, '@' | '<' | '>') {
            return Err(ParseEmailError::InvalidNameCharacter { character: c });
        }
        check_name_char(c)?;
    }
    if part.matches('"').count() % 2 != 0 {
        return Err(ParseEmailError::UnbalancedQuote {
            name: part.to_string(),
        });
    }
    Ok(part.to_string())
}

fn check_name_char(character: char) -> Result<(), ParseEmailError> {
    if character.is_control() {
        Err(ParseEmailError::InvalidNameCharacter { character })
    } else {
        Ok(())
    }
}

/// Replaces each control character, including line breaks, with a space.
fn replace_control_chars(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Writes a name, quoting and escaping it if it has anything other than
/// atom characters and single spaces between words.
fn write_name(f: &mut fmt::Formatter<'_>, name: &str) -> fmt::Result {
    if is_plain_name(name) {
        return f.write_str(name);
    }

    f.write_char('"')?;
    for c in name.chars() {
        if matches!(c, '"' | '\\') {
            f.write_char('\\')?;
        }
        f.write_char(c)?;
    }
    f.write_char('"')
}

/// Returns true if `name` can be written without quotes: words of atom
/// characters separated by single spaces.
fn is_plain_name(name: &str) -> bool {
    name.split(' ')
        .all(|word| !word.is_empty() && word.chars().all(is_atom_char))
}

/// Returns true for characters that RFC 5322 allows in an unquoted word.
/// Non-ASCII letters are allowed too.
fn is_atom_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || "!#$%&'*+-/=?^_`{|}~".contains(c)
        || (!c.is_ascii() && c.is_alphabetic())
}

/// Represents an email message to be sent via Mailgun.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// The sender of the email.
    pub from: EmailAddress,

    /// The recipients of the email.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<EmailAddress>,

    /// The CC recipients of the email.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<EmailAddress>,

    /// The BCC recipients of the email.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bcc: Vec<EmailAddress>,

    /// The subject of the email.
    pub subject: String,

    /// The body of the email.
    #[serde(flatten)]
    pub body: Body,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            from: EmailAddress {
                name: None,
                email: "dev@example.com".into(),
            },
            to: Default::default(),
            cc: Default::default(),
            bcc: Default::default(),
            subject: Default::default(),
            body: Default::default(),
        }
    }
}

/// Represents the body of an email message.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Body {
    /// The HTML body of the email.
    pub html: Option<Html>,

    /// The text body of the email.
    pub text: Option<Text>,
}

/// Represents the HTML body of an email message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Html(pub String);

impl From<Html> for Body {
    fn from(html: Html) -> Self {
        Self {
            html: Some(html),
            text: None,
        }
    }
}

/// Represents the text body of an email message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Text(pub String);

impl From<Text> for Body {
    fn from(text: Text) -> Self {
        Self {
            html: None,
            text: Some(text),
        }
    }
}

/// Represents the response from the MailGun API after sending an email.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageResponse {
    /// The unique identifier of the email message.
    pub id: String,

    /// A human-readable message indicating the result of the email send operation.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(name: Option<&str>, email: &str) -> EmailAddress {
        EmailAddress {
            name: name.map(String::from),
            email: email.into(),
        }
    }

    fn parse(s: &str) -> EmailAddress {
        s.parse()
            .unwrap_or_else(|e| panic!("{s:?} should parse: {e}"))
    }

    fn fields(address: &EmailAddress) -> (Option<String>, String) {
        (address.name.clone(), address.email.clone())
    }

    /// The value `address` is sent as, through the same Serialize impl that
    /// `send_email` uses.
    fn serialized(address: &EmailAddress) -> Result<String, serde_json::Error> {
        serde_json::to_value(address).map(|v| v.as_str().unwrap().to_string())
    }

    #[test]
    fn display_leaves_plain_names_unquoted() {
        assert_eq!(
            addr(Some("Jane Doe"), "j@example.com").to_string(),
            "Jane Doe <j@example.com>"
        );
        assert_eq!(
            addr(Some("Jane"), "j@example.com").to_string(),
            "Jane <j@example.com>"
        );
        assert_eq!(
            addr(Some("Seán O'Brien"), "j@example.com").to_string(),
            "Seán O'Brien <j@example.com>"
        );
        assert_eq!(addr(None, "j@example.com").to_string(), "j@example.com");
    }

    #[test]
    fn display_quotes_names_with_special_characters() {
        assert_eq!(
            addr(Some("Doe, Jane"), "j@example.com").to_string(),
            r#""Doe, Jane" <j@example.com>"#
        );
        assert_eq!(
            addr(Some("J. Doe"), "j@example.com").to_string(),
            r#""J. Doe" <j@example.com>"#
        );
        assert_eq!(
            addr(Some("Jane  Doe"), "j@example.com").to_string(),
            r#""Jane  Doe" <j@example.com>"#
        );
        assert_eq!(
            addr(Some(" Jane"), "j@example.com").to_string(),
            r#"" Jane" <j@example.com>"#
        );
        assert_eq!(
            addr(Some("Mallory <m@example.net>"), "j@example.com").to_string(),
            r#""Mallory <m@example.net>" <j@example.com>"#
        );
        assert_eq!(
            addr(Some("Jane ✨"), "j@example.com").to_string(),
            r#""Jane ✨" <j@example.com>"#
        );
    }

    #[test]
    fn display_escapes_quotes_and_backslashes() {
        assert_eq!(
            addr(Some(r#"Say "hi" \ bye"#), "j@example.com").to_string(),
            r#""Say \"hi\" \\ bye" <j@example.com>"#
        );
    }

    #[test]
    fn display_replaces_control_characters_with_spaces() {
        assert_eq!(
            addr(Some("Jane\tDoe"), "j@example.com").to_string(),
            "Jane Doe <j@example.com>"
        );
        assert_eq!(
            addr(Some("Jane\r\nBcc: m@example.net"), "j@example.com").to_string(),
            r#""Jane  Bcc: m@example.net" <j@example.com>"#
        );
    }

    #[test]
    fn display_omits_blank_names() {
        assert_eq!(addr(Some(""), "j@example.com").to_string(), "j@example.com");
        assert_eq!(
            addr(Some("\r\n "), "j@example.com").to_string(),
            "j@example.com"
        );
    }

    #[test]
    fn parses_each_supported_form() {
        assert_eq!(
            fields(&parse("j@example.com")),
            (None, "j@example.com".into())
        );
        assert_eq!(
            fields(&parse("<j@example.com>")),
            (None, "j@example.com".into())
        );
        assert_eq!(
            fields(&parse("Jane Doe <j@example.com>")),
            (Some("Jane Doe".into()), "j@example.com".into())
        );
        assert_eq!(
            fields(&parse("Doe, Jane <j@example.com>")),
            (Some("Doe, Jane".into()), "j@example.com".into())
        );
        assert_eq!(
            fields(&parse(r#""Doe, \"Jane\" \\ X" <j@example.com>"#)),
            (Some(r#"Doe, "Jane" \ X"#.into()), "j@example.com".into())
        );
    }

    #[test]
    fn trims_outer_whitespace() {
        assert_eq!(
            fields(&parse("  Jane <j@example.com>\n")),
            (Some("Jane".into()), "j@example.com".into())
        );
    }

    #[test]
    fn rejects_bare_names_without_angle_brackets() {
        assert!(matches!(
            "not an address".parse::<EmailAddress>(),
            Err(ParseEmailError::MissingAngleBrackets { .. })
        ));
    }

    #[test]
    fn rejects_address_lists() {
        assert!(matches!(
            "a@example.com,b@example.com".parse::<EmailAddress>(),
            Err(ParseEmailError::InvalidCharacter { character: ',', .. })
        ));
        assert!(
            "a@example.com, b@example.com"
                .parse::<EmailAddress>()
                .is_err()
        );
        assert!(
            "<a@example.com>, <b@example.com>"
                .parse::<EmailAddress>()
                .is_err()
        );
    }

    #[test]
    fn rejects_unquoted_names_with_at_or_angle_brackets() {
        assert_eq!(
            "Jane@Doe <j@example.com>"
                .parse::<EmailAddress>()
                .unwrap_err(),
            ParseEmailError::InvalidNameCharacter { character: '@' }
        );
        assert_eq!(
            "Jane <Doe <j@example.com>"
                .parse::<EmailAddress>()
                .unwrap_err(),
            ParseEmailError::InvalidNameCharacter { character: '<' }
        );
    }

    #[test]
    fn rejects_unbalanced_quotes() {
        assert!(matches!(
            r#"Jo"hn <j@example.com>"#.parse::<EmailAddress>(),
            Err(ParseEmailError::UnbalancedQuote { .. })
        ));
        assert!(matches!(
            r#""Jane <j@example.com>"#.parse::<EmailAddress>(),
            Err(ParseEmailError::UnbalancedQuote { .. })
        ));
    }

    #[test]
    fn rejects_text_after_a_quoted_name() {
        assert!(matches!(
            r#""Jane" Doe <j@example.com>"#.parse::<EmailAddress>(),
            Err(ParseEmailError::MalformedName { .. })
        ));
    }

    #[test]
    fn rejects_stray_angle_brackets() {
        assert!(matches!(
            "j@example.com>".parse::<EmailAddress>(),
            Err(ParseEmailError::UnbalancedAngleBrackets { .. })
        ));
    }

    #[test]
    fn rejects_control_characters_in_names() {
        assert_eq!(
            "Jane\nDoe <j@example.com>"
                .parse::<EmailAddress>()
                .unwrap_err(),
            ParseEmailError::InvalidNameCharacter { character: '\n' }
        );
    }

    #[test]
    fn rejects_empty_input() {
        assert_eq!(
            "".parse::<EmailAddress>().unwrap_err(),
            ParseEmailError::Empty
        );
        assert_eq!(
            "   ".parse::<EmailAddress>().unwrap_err(),
            ParseEmailError::Empty
        );
    }

    #[test]
    fn rejects_malformed_addresses() {
        assert!(matches!(
            "jane.example.com".parse::<EmailAddress>(),
            Err(ParseEmailError::MissingAtSign { .. })
        ));
        assert!(matches!(
            "Jane <jane>".parse::<EmailAddress>(),
            Err(ParseEmailError::MissingAtSign { .. })
        ));
        assert!(matches!(
            "@example.com".parse::<EmailAddress>(),
            Err(ParseEmailError::EmptyLocalPart { .. })
        ));
        assert!(matches!(
            "j@".parse::<EmailAddress>(),
            Err(ParseEmailError::EmptyDomain { .. })
        ));
        assert!(matches!(
            "a@b@example.com".parse::<EmailAddress>(),
            Err(ParseEmailError::TooManyAtSigns { .. })
        ));
        assert!(matches!(
            r#"j"x@example.com"#.parse::<EmailAddress>(),
            Err(ParseEmailError::InvalidCharacter { character: '"', .. })
        ));
    }

    #[test]
    fn parsed_addresses_survive_display_and_parse_again() {
        let inputs = [
            "j@example.com",
            "Jane Doe <j@example.com>",
            "Doe, Jane <j@example.com>",
            r#""Doe, \"Jane\" \\ X" <j@example.com>"#,
            r#""Mallory <m@example.net>" <j@example.com>"#,
            r#""  padded  " <j@example.com>"#,
            "Zoë Ångström <j@example.com>",
            "田中 太郎 <j@example.com>",
            r#""" <j@example.com>"#,
            r#"Jo"h"n <j@example.com>"#,
            r#""a\"b" <j@example.com>"#,
        ];
        for input in inputs {
            let first = parse(input);
            let second = parse(&first.to_string());
            assert_eq!(fields(&first), fields(&second), "round trip of {input:?}");
        }
    }

    #[test]
    fn serialized_name_cannot_add_a_recipient() {
        let injected = addr(Some("Jane <m@example.net>, Jane"), "j@example.com");
        assert_eq!(
            serialized(&injected).unwrap(),
            r#""Jane <m@example.net>, Jane" <j@example.com>"#
        );

        let with_newline = addr(Some("Jane\r\nBcc: m@example.net"), "j@example.com");
        let out = serialized(&with_newline).unwrap();
        assert!(!out.contains('\r') && !out.contains('\n'));
        assert_eq!(
            parse(&out).name.as_deref(),
            Some("Jane  Bcc: m@example.net")
        );
    }

    #[test]
    fn serialize_rejects_injected_addresses() {
        for email in [
            "a@example.com, b@example.com",
            "a@example.com\r\nBcc: m@example.net",
            "a@example.com; b@example.com",
            "a@example.com>",
            "not an address",
            "",
        ] {
            assert!(serialized(&addr(None, email)).is_err(), "{email:?}");
            assert!(
                serialized(&addr(Some("Jane"), email)).is_err(),
                "named {email:?}"
            );
        }
    }

    #[test]
    fn serialize_accepts_plain_addresses() {
        assert_eq!(
            serialized(&addr(Some("Jane Doe"), "j@example.com")).unwrap(),
            "Jane Doe <j@example.com>"
        );
        assert_eq!(
            serialized(&addr(None, "j+tag@mail.example.com")).unwrap(),
            "j+tag@mail.example.com"
        );
    }

    #[test]
    fn message_form_has_one_field_per_recipient() {
        let message = Message {
            from: addr(Some("Doe, Jane"), "j@example.com"),
            to: vec![
                addr(None, "a@example.com"),
                addr(Some("Bob Smith"), "b@example.com"),
            ],
            cc: vec![],
            bcc: vec![addr(Some("x, y"), "c@example.com")],
            subject: "Hi".into(),
            body: Text("hello".into()).into(),
        };

        let form = formdata::to_form(&message).unwrap();
        let parts: Vec<(&str, &str)> = form.parts().iter().map(|p| (p.name(), p.data())).collect();
        assert_eq!(
            parts,
            vec![
                ("from", r#""Doe, Jane" <j@example.com>"#),
                ("to", "a@example.com"),
                ("to", "Bob Smith <b@example.com>"),
                ("bcc", r#""x, y" <c@example.com>"#),
                ("subject", "Hi"),
                ("text", "hello"),
            ]
        );
    }

    #[test]
    fn message_with_injected_recipient_is_not_sent() {
        let message = Message {
            to: vec![addr(None, "a@example.com, b@example.com")],
            ..Default::default()
        };
        assert!(formdata::to_form(&message).is_err());
    }
}
