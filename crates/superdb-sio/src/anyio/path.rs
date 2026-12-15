//! A file's format from its name (Go's `sio.FormatFromPath` and
//! `anyio.ReadFormatFromPath`).

/// Go's `sio.FormatFromPath`: the format a file extension names, or ""
/// for none.
pub fn format_from_extension(path: &str) -> &'static str {
    // Go's filepath.Ext: the suffix from the final '.' in the final
    // path element.
    let base = path.rsplit('/').next().unwrap_or(path);
    let ext = base.rfind('.').map_or("", |i| &base[i..]);
    match ext {
        ".arrows" => "arrows",
        ".bsup" => "bsup",
        ".csv" => "csv",
        ".json" | ".jsonl" | ".ndjson" => "json",
        ".parquet" => "parquet",
        ".sup" => "sup",
        ".text" | ".txt" => "line",
        ".tsv" => "tsv",
        _ => "",
    }
}

/// Go's `anyio.ReadFormatFromPath`: the format to read `path` as when no
/// format is given, from its extension (ignoring a final `.gz`).  An
/// HTTP, HTTPS or S3 object without one, or standard input (by Go's
/// `URI.String`, so `file:/dev/stdin` and `/dev/../dev/stdin` count), is
/// "auto" (detected), and any other path is "", which leaves the choice
/// to the caller's default.
pub fn read_format_from_path(path: &str) -> &'static str {
    let f = format_from_extension(strip_gz(path));
    match crate::uri::Uri::parse(path) {
        // Go falls back to the extension of a path that doesn't parse.
        Err(_) => f,
        Ok(crate::uri::Uri::Remote(_)) => {
            // Go looks at the URL's path, so a query string doesn't hide
            // the extension.
            let rest = &path[path.find(':').expect("a scheme") + 1..];
            let upath = crate::uri::url_path(rest).unwrap_or_default();
            let f = format_from_extension(strip_gz(&String::from_utf8_lossy(&upath)));
            if f.is_empty() { "auto" } else { f }
        }
        Ok(_) if !f.is_empty() => f,
        Ok(_) => match crate::uri::go_string(path).as_str() {
            "/dev/fd/0" | "/dev/stdin" | "stdio:stdin" => "auto",
            _ => "",
        },
    }
}

fn strip_gz(path: &str) -> &str {
    path.strip_suffix(".gz").unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(read_format_from_path("a/b.csv"), "csv");
        assert_eq!(read_format_from_path("b.json.gz"), "json");
        assert_eq!(read_format_from_path("x.ndjson"), "json");
        assert_eq!(read_format_from_path("dir.sup/file"), "");
        assert_eq!(read_format_from_path("file"), "");
        assert_eq!(read_format_from_path("stdio:stdin"), "auto");
        assert_eq!(read_format_from_path("/dev/stdin"), "auto");
        assert_eq!(read_format_from_path("http://h/api?x=1"), "auto");
        assert_eq!(read_format_from_path("https://h/a.tsv?x=1"), "tsv");
        assert_eq!(read_format_from_path("s3://b/k.parquet"), "parquet");
        assert_eq!(read_format_from_path("http:k.csv"), "auto");
        assert_eq!(read_format_from_path("file:/dev/stdin"), "auto");
        assert_eq!(read_format_from_path("file:///dev/fd/0"), "auto");
        assert_eq!(read_format_from_path("/dev/../dev/stdin"), "auto");
        assert_eq!(read_format_from_path("file:/x%zz.csv"), "csv");
    }
}
