pub use matchit::Params;

/// The method of routes for all methods. No request has it: a method is never empty.
pub(crate) const ALL: &str = "";

/// Finds what is registered for a method and path, with the path syntax of Express. `T` is what a
/// route leads to, usually a handler.
///
/// ```
/// let mut routes = linet_http::RouteTable::default();
/// routes.add("GET", "/posts/:id", "one post");
/// routes.all("/files/*path", "a file");
///
/// let (value, params) = routes.find("GET", "/posts/7?full=1").unwrap();
/// assert_eq!((*value, params.get("id")), ("one post", Some("7")));
/// assert!(routes.find("POST", "/posts/7").is_none());
/// ```
///
/// In a path, `:name` stands for one segment or a part of it, and `*name` at the end for all
/// that is left, which is at least one byte. A `/` at the end makes no difference, except that
/// `*name` includes it. Upper and lower case are different, unlike in Express.
///
/// Also unlike in Express, the order of registration does not matter: fixed text wins over
/// `:name`, and a route with `*name` is used only if none without it matches (so `/:a/:b` wins
/// over `/static/*path`). Before all that, a route for the method of the request wins over one
/// for all methods.
pub struct RouteTable<T> {
    /// By method. Not one tree for all methods: then `POST /posts/new` would hide
    /// `GET /posts/:id` from a `GET /posts/new`.
    trees: Vec<(String, Trees<T>)>,
}

/// The routes of one method.
struct Trees<T> {
    /// Routes without `*name`. Neither they nor the paths to find have a `/` at the end.
    plain: matchit::Router<T>,
    /// Routes with `*name`. On their own, because `matchit` refuses `/:a` next to `/*b`.
    wildcard: matchit::Router<T>,
}

impl<T> Default for RouteTable<T> {
    fn default() -> Self {
        Self { trees: Vec::new() }
    }
}

impl<T> RouteTable<T> {
    /// Registers `value` for one method, which is case-sensitive.
    ///
    /// # Panics
    /// If the path is not valid, or conflicts with an earlier one for this method.
    pub fn add(&mut self, method: &str, path: &str, value: T) {
        let route = translate(path);
        let known = self.trees.iter().position(|(name, _)| name == method);
        let at = known.unwrap_or_else(|| {
            let trees = Trees {
                plain: matchit::Router::new(),
                wildcard: matchit::Router::new(),
            };
            self.trees.push((method.to_owned(), trees));
            self.trees.len() - 1
        });
        let trees = &mut self.trees[at].1;
        let tree = if route.contains("{*") {
            &mut trees.wildcard
        } else {
            &mut trees.plain
        };
        if let Err(e) = tree.insert(route, value) {
            panic!("route {method} {path}: {e}");
        }
    }

    /// Registers `value` for all methods.
    ///
    /// # Panics
    /// Like [`add`](Self::add).
    pub fn all(&mut self, path: &str, value: T) {
        self.add(ALL, path, value);
    }

    /// Finds the route for a request, and the parts of its path that the names stand for, not
    /// percent-decoded. The query in `target` is ignored.
    ///
    /// `HEAD` gets the route for `GET` if it has none of its own.
    pub fn find<'r, 't>(
        &'r self,
        method: &str,
        target: &'t str,
    ) -> Option<(&'r T, Params<'r, 't>)> {
        let path = target.split_once('?').map_or(target, |(path, _)| path);
        if !path.starts_with('/') {
            return None; // `*`, for example
        }
        let trimmed = path.strip_suffix('/').unwrap_or(path);
        let get = (method == "HEAD").then_some("GET");
        let mut methods = [Some(method), get, Some(ALL)].into_iter().flatten();
        methods.find_map(|method| {
            let (_, trees) = self.trees.iter().find(|(name, _)| name == method)?;
            let found = trees.plain.at(trimmed);
            let found = found.or_else(|_| trees.wildcard.at(path)).ok()?;
            Some((found.value, found.params))
        })
    }
}

/// Turns the syntax of Express into that of `matchit`, without a `/` at the end:
/// `/posts/:id/` becomes `/posts/{id}`.
fn translate(path: &str) -> String {
    assert!(path.starts_with('/'), "route {path}: must start with /");
    // The first ones mean something in Express that is not supported. A target is always ASCII,
    // so any other character could never match.
    assert!(
        !path.contains(|c: char| "{}()[]+?!\\".contains(c) || !c.is_ascii_graphic()),
        "route {path}: must be ASCII without spaces or any of {{}}()[]+?!\\"
    );
    let mut route = String::new();
    let mut rest = path.strip_suffix('/').unwrap_or(path);
    while let Some(start) = rest.find([':', '*']) {
        let (text, name) = rest.split_at(start);
        let (sign, name) = name.split_at(1);
        let end = name.find(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        let (name, after) = name.split_at(end.unwrap_or(name.len()));
        let star = if sign == "*" { sign } else { "" };
        // `matchit` takes it, but only the first value could be read.
        assert!(
            !route.contains(&format!("{{{name}}}")),
            "route {path}: two parts are called {name}"
        );
        route += &format!("{text}{{{star}{name}}}");
        rest = after;
    }
    route + rest
}

#[cfg(test)]
mod tests {
    use std::panic::catch_unwind;

    use super::*;

    /// Every route leads to its own path.
    fn router(routes: &[(&str, &'static str)]) -> RouteTable<&'static str> {
        let mut router = RouteTable::default();
        for &(method, path) in routes {
            router.add(method, path, path);
        }
        router
    }

    /// The path of the route that was found, then `name=value` for each parameter.
    fn find(router: &RouteTable<&str>, method: &str, target: &str) -> Option<String> {
        let (route, params) = router.find(method, target)?;
        let params = params
            .iter()
            .map(|(name, value)| format!(" {name}={value}"));
        Some(route.to_string() + &params.collect::<String>())
    }

    #[test]
    fn finds_the_most_specific_route() {
        let router = router(&[
            ("GET", "/*rest"),
            ("GET", "/"),
            ("GET", "/posts/:id"),
            ("GET", "/posts/new"),
            ("GET", "/posts/:id/comments/:comment_id"),
            ("GET", "/img-:name.png"),
            ("GET", "/slash/"),
            ("GET", "/files/*path"),
            ("GET", "/files/:name"),
        ]);
        for (target, expected) in [
            ("/", "/"),
            ("/?a=/posts/1", "/"),
            ("/posts/7", "/posts/:id id=7"),
            ("/posts/7/", "/posts/:id id=7"),
            ("/posts/7?a=b?c", "/posts/:id id=7"),
            ("/posts/a%2Fb", "/posts/:id id=a%2Fb"),
            ("/posts/new", "/posts/new"),
            ("/posts/new/", "/posts/new"),
            ("/posts/newer", "/posts/:id id=newer"),
            // Starts like a fixed route, but is not one.
            (
                "/posts/new/comments/2",
                "/posts/:id/comments/:comment_id id=new comment_id=2",
            ),
            ("/img-a.png", "/img-:name.png name=a"),
            ("/slash", "/slash/"),
            ("/slash/", "/slash/"),
            ("/files/a/b", "/files/*path path=a/b"),
            ("/files/a/b/", "/files/*path path=a/b/"),
            ("/files/a", "/files/:name name=a"),
            ("/files/a/", "/files/:name name=a"),
            // An empty wildcard does not match, so the next best route does.
            ("/files/", "/*rest rest=files/"),
            ("/posts//", "/*rest rest=posts//"),
            ("/Posts/7", "/*rest rest=Posts/7"),
        ] {
            let found = find(&router, "GET", target);
            assert_eq!(found.as_deref(), Some(expected), "{target}");
        }
    }

    #[test]
    fn a_wildcard_comes_last_even_with_more_fixed_text() {
        let router = router(&[("GET", "/static/*path"), ("GET", "/:a/:b")]);
        for (target, expected) in [
            ("/static/x", "/:a/:b a=static b=x"),
            ("/static/x/y", "/static/*path path=x/y"),
        ] {
            let found = find(&router, "GET", target);
            assert_eq!(found.as_deref(), Some(expected), "{target}");
        }
    }

    #[test]
    fn the_root_matches_only_itself() {
        // Last, so that it is added to a tree that has routes.
        let router = router(&[("GET", "/posts/:id"), ("GET", "/about"), ("GET", "/")]);
        for (target, expected) in [
            ("/", Some("/")),
            ("/about", Some("/about")),
            ("/posts/1", Some("/posts/:id id=1")),
            ("//", None),
            ("/posts", None),
            ("/posts/", None),
        ] {
            let found = find(&router, "GET", target);
            assert_eq!(found.as_deref(), expected, "{target}");
        }
    }

    #[test]
    fn a_target_that_is_no_path_matches_nothing() {
        let router = router(&[("GET", "/"), ("GET", "/*rest"), ("GET", "/:a")]);
        for target in ["", "*", "?", "a:443", "http://a/", "posts"] {
            assert_eq!(find(&router, "GET", target), None, "{target}");
        }
        assert_eq!(find(&RouteTable::default(), "GET", "/"), None);
    }

    #[test]
    fn methods() {
        let mut router = RouteTable::default();
        router.all("/a", "all");
        router.all("/b", "all");
        router.add("GET", "/a", "get");
        router.add("POST", "/a", "post");
        router.add("HEAD", "/h", "head");
        router.add("GET", "/h", "get");
        // The same path with another name, and one that a fixed path of POST must not hide.
        router.add("GET", "/posts/:id", "get");
        router.add("POST", "/posts/:name", "post");
        router.add("POST", "/posts/new", "post new");
        for (method, target, expected) in [
            ("GET", "/a", Some("get")),
            ("POST", "/a", Some("post")),
            ("HEAD", "/a", Some("get")),
            ("PUT", "/a", Some("all")),
            ("get", "/a", Some("all")), // methods are case-sensitive
            ("HEAD", "/b", Some("all")),
            ("HEAD", "/h", Some("head")),
            ("POST", "/h", None),
            ("GET", "/posts/new", Some("get id=new")),
            ("POST", "/posts/new", Some("post new")),
            ("POST", "/posts/x", Some("post name=x")),
            ("DELETE", "/posts/x", None),
        ] {
            let found = find(&router, method, target);
            assert_eq!(found.as_deref(), expected, "{method} {target}");
        }
    }

    #[test]
    fn a_bad_route_panics_at_once() {
        for routes in [
            &["/a", "/a"][..],
            &["/a", "/a/"],
            &["/:a", "/:b"],
            &["/*a", "/*b"],
            &["/:a/*b", "/*c"], // would be clear, but `matchit` cannot do it
            &[""],
            &["a"],
            &["/:"],
            &["/*"],
            &["/:/a"],
            &["/*a/b"],
            &["/:a-:b"],
            &["/:a/:a"],
            &["/:a/b/*a"],
            &["/{a}"],
            &["/a{/:b}"],
            &["/a?"],
            &["/a b"],
            &["/caf\u{e9}"],
        ] {
            let result = catch_unwind(|| {
                let mut router = RouteTable::default();
                for path in routes {
                    router.add("GET", path, ());
                }
            });
            assert!(result.is_err(), "{routes:?}");
        }
    }
}
