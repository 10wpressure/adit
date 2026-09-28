//! Connection strings that are not URLs.
//!
//! sqlx wants `mysql://user:pass@host:3306/db`. Go's driver — and therefore
//! `DataGrip`, dbee, and most things that have ever written a MySQL DSN into a
//! password store — wants `user:pass@tcp(host:3306)/db`. sqlx does not
//! reject the second form. It accepts it and parses it as a *database name*
//! against localhost:
//!
//! ```text
//! u:p@tcp(h:3306)/d  ->  host="localhost" port=3306 db="p@tcp(h:3306)/d"
//! ```
//!
//! So a profile holding a Go DSN would quietly connect somewhere else
//! entirely. That is worth understanding rather than refusing.

/// A Go-style MySQL DSN, taken apart.
///
/// The pieces are handed to the driver as fields, never spliced back into a
/// URL: a password containing `@`, `/` or `#` would need percent-encoding
/// and getting that wrong is the same bug in a new costume.
#[derive(Debug, PartialEq, Eq)]
pub struct GoDsn {
    pub user: String,
    pub password: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    /// `tls=` translated to what sqlx calls it
    pub ssl_mode: Option<&'static str>,
}

/// `[user[:password]@]tcp(host[:port])[/database][?params]`
///
/// Returns `None` for anything with a url scheme, and for anything without
/// the `tcp(` marker — the one part of the form that cannot be mistaken for
/// something else.
pub fn parse_go_mysql(dsn: &str) -> Option<GoDsn> {
    let dsn = strip_jdbc(dsn);
    if scheme(dsn).is_some() {
        return None;
    }
    let open = dsn.find("tcp(")?;
    let close = dsn[open..].find(')')? + open;

    let credentials = dsn[..open].strip_suffix('@').unwrap_or("");
    let (user, password) = match credentials.split_once(':') {
        Some((u, p)) => (u.to_owned(), p.to_owned()),
        None => (credentials.to_owned(), String::new()),
    };

    let address = &dsn[open + 4..close];
    let (host, port) = match address.rsplit_once(':') {
        Some((h, p)) => (h.to_owned(), p.parse().ok()?),
        None => (address.to_owned(), 3306),
    };

    let tail = dsn[close + 1..].strip_prefix('/').unwrap_or("");
    let (database, params) = match tail.split_once('?') {
        Some((d, q)) => (d.to_owned(), q),
        None => (tail.to_owned(), ""),
    };

    Some(GoDsn {
        user,
        password,
        host,
        port,
        database,
        ssl_mode: ssl_mode(params),
    })
}

/// Go's `tls=` values in sqlx's vocabulary. `skip-verify` is the one that
/// matters here: these servers set `require_secure_transport=ON` and present
/// a self-signed certificate, so the connection must be encrypted and
/// unverified. sqlx spells that `REQUIRED`; `VERIFY_CA` is the one that
/// checks the chain.
fn ssl_mode(params: &str) -> Option<&'static str> {
    params.split('&').find_map(|kv| match kv.split_once('=') {
        Some(("tls", v)) => Some(match v {
            "skip-verify" => "REQUIRED",
            "true" => "VERIFY_CA",
            "false" => "DISABLED",
            _ => "PREFERRED",
        }),
        _ => None,
    })
}

/// Drop a `jdbc:` prefix. Every JDBC url is a driver url with that glued on
/// the front, so understanding it costs four characters and saves the user
/// editing a secret store to please us.
///
/// The parameters after it may still be JDBC's rather than the driver's
/// (`useSSL`, `serverTimezone`), which the driver will complain about on its
/// own terms. That is a better error than ours would be.
pub fn strip_jdbc(raw: &str) -> &str {
    raw.strip_prefix("jdbc:").unwrap_or(raw)
}

/// The scheme, if there is one. `None` means the string is not a url — a Go
/// DSN starts with a username, or with `tcp(` when there is none.
pub fn scheme(raw: &str) -> Option<&str> {
    let (scheme, _) = strip_jdbc(raw).split_once("://")?;
    (!scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+'))
    .then_some(scheme)
}

/// A `clickhouse://` DSN taken apart.
///
/// The HTTP protocol wants the database as a query parameter and the
/// credentials as headers, so a DSN carrying them in the url — which is how
/// every other `ClickHouse` tool writes one — has to be decomposed rather than
/// handed over whole. Leaving the database in the path produces
/// `There is no handle /mydb`, a puzzling way to learn this.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ClickHouseTarget {
    /// `scheme://host[:port]`, nothing more
    pub url: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
}

/// `clickhouse://` is what other tools write; adit speaks HTTP.
///
/// The scheme maps cleanly, the port does not: 9000 and 9440 are the native
/// TCP protocol, which the HTTP client cannot speak at all. Rewriting the
/// port silently would point the profile at one that may not be listening.
pub fn clickhouse_target(url: &str) -> Result<ClickHouseTarget, String> {
    let url = strip_jdbc(url);
    let Some((scheme, rest)) = url.split_once("://") else {
        return Ok(ClickHouseTarget {
            url: url.to_owned(),
            ..Default::default()
        });
    };
    let http = match scheme {
        "clickhouse" | "ch" => "http",
        "clickhouses" | "chs" => "https",
        other => other,
    };

    // the query string goes first, so nothing inside it can be mistaken for
    // structure
    let (rest, _params) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (credentials, host) = match authority.rsplit_once('@') {
        Some((c, h)) => (Some(c), h),
        None => (None, authority),
    };
    let (user, password) = match credentials {
        Some(c) => match c.split_once(':') {
            Some((u, p)) => (Some(u.to_owned()), Some(p.to_owned())),
            None => (Some(c.to_owned()), None),
        },
        None => (None, None),
    };

    let port = host
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok());
    if matches!(port, Some(9000 | 9440)) {
        return Err(format!(
            "port {} is ClickHouse's native TCP protocol; adit speaks HTTP, \
             so use 8123 (or 8443 for TLS)",
            port.unwrap_or_default()
        ));
    }

    Ok(ClickHouseTarget {
        url: format!("{http}://{host}"),
        user,
        password,
        database: (!path.is_empty()).then(|| path.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_go_dsn_is_taken_apart_rather_than_mangled() {
        let d = parse_go_mysql("reader:s3cret@tcp(db.internal:3306)/appdb?tls=skip-verify")
            .expect("a tcp( dsn");
        assert_eq!(d.user, "reader");
        assert_eq!(d.password, "s3cret");
        assert_eq!(d.host, "db.internal");
        assert_eq!(d.port, 3306);
        assert_eq!(d.database, "appdb");
        // encrypt, do not verify — these servers present a self-signed cert
        assert_eq!(d.ssl_mode, Some("REQUIRED"));
    }

    #[test]
    fn the_optional_parts_are_optional() {
        let d = parse_go_mysql("tcp(h)/").expect("bare");
        assert_eq!(d.host, "h");
        assert_eq!(d.port, 3306);
        assert_eq!(d.user, "");
        assert_eq!(d.database, "");
        assert_eq!(d.ssl_mode, None);
    }

    /// A password with a `@` or a `/` is exactly why the pieces are handed
    /// over as fields instead of being spliced into a url.
    #[test]
    fn a_hostile_password_survives() {
        let d = parse_go_mysql("u:p@ss/w@rd@tcp(h:3306)/d").expect("dsn");
        assert_eq!(d.password, "p@ss/w@rd");
        assert_eq!(d.host, "h");
    }

    #[test]
    fn a_jdbc_prefix_is_understood_rather_than_refused() {
        assert_eq!(strip_jdbc("jdbc:mysql://h/d"), "mysql://h/d");
        assert_eq!(scheme("jdbc:postgresql://h/d"), Some("postgresql"));
        assert_eq!(
            clickhouse_target("jdbc:clickhouse://h:8123/d").unwrap().url,
            "http://h:8123"
        );
    }

    #[test]
    fn a_scheme_is_only_a_scheme() {
        assert_eq!(scheme("mysql://h/d"), Some("mysql"));
        // a Go dsn starts with a username, not a scheme
        assert_eq!(scheme("u:p@tcp(h:3306)/d"), None);
        assert_eq!(scheme("tcp(h)/d"), None);
    }

    #[test]
    fn a_url_is_not_a_go_dsn() {
        assert!(parse_go_mysql("mysql://u:p@h:3306/d").is_none());
        assert!(parse_go_mysql("postgresql://u@h/d").is_none());
    }

    #[test]
    fn a_clickhouse_dsn_is_taken_apart() {
        let t = clickhouse_target("clickhouse://bob:pw@h:8123/analytics").unwrap();
        // the database belongs in a query parameter, not the path: leaving
        // it there produces "There is no handle /analytics"
        assert_eq!(t.url, "http://h:8123");
        assert_eq!(t.user.as_deref(), Some("bob"));
        assert_eq!(t.password.as_deref(), Some("pw"));
        assert_eq!(t.database.as_deref(), Some("analytics"));
    }

    #[test]
    fn clickhouse_schemes_become_http() {
        assert_eq!(
            clickhouse_target("clickhouses://h:8443").unwrap().url,
            "https://h:8443"
        );
        let t = clickhouse_target("http://h:8123").unwrap();
        assert_eq!(t.url, "http://h:8123");
        assert_eq!(t.database, None);
    }

    #[test]
    fn the_native_tcp_port_is_refused_with_advice() {
        let e = clickhouse_target("clickhouse://h:9000/d").unwrap_err();
        assert!(e.contains("8123"), "{e}");
    }
}
