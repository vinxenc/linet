use linet_http::HttpError;
use validator::Validate;

/// Gives `value` back if it follows the rules of its type, which `#[derive(Validate)]` of the
/// [`validator`] crate makes from attributes. For all that a request can be read as: `json`,
/// `query_as`, `params_as` and `form_as`.
///
/// ```
/// use linet_http::App;
/// use linet_plugins::valid;
/// use serde::Deserialize;
/// use validator::Validate;
///
/// #[derive(Deserialize, Validate)]
/// struct NewPost {
///     #[validate(length(min = 1, max = 100, message = "must have 1 to 100 characters"))]
///     title: String,
/// }
///
/// let mut app = App::new();
/// app.post("/posts", async |req, res| {
///     let post: NewPost = valid(req.json()?)?;
///     Ok(res.status(201).send(post.title))
/// });
/// ```
///
/// # Errors
/// 400 with a line for each field, e.g. `title: must have 1 to 100 characters`. The
/// [`source`](HttpError::source) is a [`validator::ValidationErrors`], from which `on_error` can
/// make an answer of its own.
pub fn valid<T: Validate>(value: T) -> Result<T, HttpError> {
    value.validate().map_err(|e| HttpError::new(400, e))?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use linet_http::App;
    use serde::Deserialize;
    use validator::ValidationErrors;

    use super::*;
    use crate::testing::send;

    #[derive(Deserialize, Validate)]
    struct Page {
        #[validate(range(min = 1, max = 100, message = "must be between 1 and 100"))]
        limit: u32,
    }

    #[test]
    fn a_broken_rule_is_a_400() {
        for (target, status, body) in [
            ("/?limit=100", 200, "100"),
            ("/?limit=101", 400, "limit: must be between 1 and 100"),
            (
                "/?limit=x",
                400,
                "invalid query: invalid digit found in string",
            ),
        ] {
            let mut app = App::new();
            app.get("/", async |req, res| {
                let page: Page = valid(req.query_as()?)?;
                Ok(res.send(page.limit.to_string()))
            });
            let (got, _, text) = send(app, &format!("GET {target} HTTP/1.1\r\nHost: a\r\n\r\n"));
            assert_eq!((got, &*text), (status, body), "{target}");
        }
    }

    #[test]
    fn on_error_can_look_at_the_fields() {
        let error = valid(Page { limit: 0 }).err().unwrap();
        let errors: &ValidationErrors = error.source().downcast_ref().unwrap();
        assert!(errors.field_errors().contains_key("limit"));
    }
}
