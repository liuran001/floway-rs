//! Port of `common/media-type.ts`, with the parts of the `content-type`
//! package it uses.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaType {
    essence: String,
    slash: usize,
}

impl MediaType {
    /// The type of a `Content-Type` value, without its parameters. `None` for
    /// one RFC 9110 does not allow.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.split_once(';').map_or(value, |(essence, _)| essence);
        let essence = value.trim_matches([' ', '\t']).to_lowercase();
        let slash = essence.find('/')?;
        let is_token = |token: &str| !token.is_empty() && token.bytes().all(is_token_byte);
        (is_token(&essence[..slash]) && is_token(&essence[slash + 1..])).then_some(Self { essence, slash })
    }

    pub fn essence(&self) -> &str {
        &self.essence
    }

    pub fn kind(&self) -> &str {
        &self.essence[..self.slash]
    }

    pub fn subtype(&self) -> &str {
        &self.essence[self.slash + 1..]
    }

    fn has_suffix(&self, suffix: &str) -> bool {
        self.subtype()
            .strip_suffix(suffix)
            .is_some_and(|name| name.len() > 1 && name.ends_with('+'))
    }

    pub fn is_json(&self) -> bool {
        self.essence == "application/json" || self.has_suffix("json")
    }

    pub fn is_xml(&self) -> bool {
        matches!(self.essence.as_str(), "application/xml" | "text/xml") || self.has_suffix("xml")
    }

    pub fn is_textual(&self) -> bool {
        self.kind() == "text"
            || self.is_json()
            || self.is_xml()
            || matches!(
                self.essence.as_str(),
                "application/javascript" | "application/x-www-form-urlencoded"
            )
    }

    pub fn is_image(&self) -> bool {
        self.kind() == "image"
    }

    pub fn is_event_stream(&self) -> bool {
        self.essence == "text/event-stream"
    }

    pub fn is_multipart_form_data(&self) -> bool {
        self.essence == "multipart/form-data"
    }
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}
