//! linet-http: protocol-neutral types (method, status, headers, body).

/// A response status code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(u16);

impl Status {
    pub const OK: Self = Self(200);
    pub const BAD_REQUEST: Self = Self(400);
    pub const REQUEST_TIMEOUT: Self = Self(408);
    pub const CONTENT_TOO_LARGE: Self = Self(413);
    pub const REQUEST_HEADER_FIELDS_TOO_LARGE: Self = Self(431);
    pub const NOT_IMPLEMENTED: Self = Self(501);
    pub const HTTP_VERSION_NOT_SUPPORTED: Self = Self(505);

    /// Always three digits.
    pub const fn code(self) -> u16 {
        self.0
    }

    /// The text HTTP/1 sends after the code. Clients ignore it.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::OK => "OK",
            Self::BAD_REQUEST => "Bad Request",
            Self::REQUEST_TIMEOUT => "Request Timeout",
            Self::CONTENT_TOO_LARGE => "Content Too Large",
            Self::REQUEST_HEADER_FIELDS_TOO_LARGE => "Request Header Fields Too Large",
            Self::NOT_IMPLEMENTED => "Not Implemented",
            Self::HTTP_VERSION_NOT_SUPPORTED => "HTTP Version Not Supported",
            _ => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Status;

    #[test]
    fn every_status_has_three_digits_and_a_reason() {
        for status in [
            Status::OK,
            Status::BAD_REQUEST,
            Status::REQUEST_TIMEOUT,
            Status::CONTENT_TOO_LARGE,
            Status::REQUEST_HEADER_FIELDS_TOO_LARGE,
            Status::NOT_IMPLEMENTED,
            Status::HTTP_VERSION_NOT_SUPPORTED,
        ] {
            assert!((100..1000).contains(&status.code()));
            assert!(!status.reason().is_empty(), "{status:?}");
        }
    }
}
