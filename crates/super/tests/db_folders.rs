//! `super db drop -r` when the folder's tables change while it waits for
//! confirmation, on a lake and through a service, including one from before
//! table folders.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn super_cmd(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_super"));
    c.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("SUPER_HEAD_DIR");
    c
}

fn run(home: &Path, args: &[&str]) -> String {
    let out = super_cmd(home, args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A service, killed when dropped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(home: &Path) -> (Server, String) {
    let child = super_cmd(
        home,
        &["db", "serve", "-l=127.0.0.1:0", "-portfile=port", "lake"],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    let server = Server(child);
    let start = Instant::now();
    loop {
        let port = std::fs::read_to_string(home.join("port")).unwrap_or_default();
        if let Ok(port) = port.trim().parse::<u16>() {
            return (server, format!("http://127.0.0.1:{port}"));
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "serve didn't start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn drop_while_folder_changes(home: &Path, attach: &str) {
    let db = |args: &[&str]| run(home, &[&["db", "-q", "-attach", attach], args].concat());
    for name in ["f/a", "f/b", "f/c", "f/d", "f/sub/e", "f2/a"] {
        db(&["create", name]);
    }
    let mut child = super_cmd(home, &["db", "-attach", attach, "drop", "-r", "f"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut prompt = String::new();
    out.read_line(&mut prompt).unwrap();
    assert_eq!(
        prompt,
        "Are you sure you want to delete 5 tables in folder \"f/\"? There is no going back... [y|n]\n"
    );
    // A table leaves the folder, and another takes its name.
    db(&["rename", "f/b", "kept"]);
    db(&["create", "f/b"]);
    db(&["rename", "f/c", "f/sub/c"]);
    db(&["drop", "-f", "f/d"]);
    db(&["create", "f/new"]);
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let mut deleted = String::new();
    out.read_to_string(&mut deleted).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(
        deleted,
        "table deleted: f/a\ntable deleted: f/sub/c\ntable deleted: f/sub/e\n"
    );
    let left = db(&["-f", "line", "-c", "from :tables | sort name | values name"]);
    assert_eq!(left, "f/b\nf/new\nf2/a\nkept\n");
}

#[test]
fn drop_changed_folder() {
    let tmp = tempfile::tempdir().unwrap();
    run(tmp.path(), &["db", "init", "-q", "lake"]);
    drop_while_folder_changes(tmp.path(), "lake");
}

#[test]
fn drop_changed_folder_of_service() {
    let tmp = tempfile::tempdir().unwrap();
    run(tmp.path(), &["db", "init", "-q", "lake"]);
    let (_server, url) = serve(tmp.path());
    drop_while_folder_changes(tmp.path(), &url);
}

/// Forwards connections to the service at `url`, removing the query from
/// each DELETE, which a service from before table folders ignores.
fn old_service(url: &str) -> String {
    let addr = url.strip_prefix("http://").unwrap().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let old = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut service = TcpStream::connect(&addr).unwrap();
            let (mut from, mut to) = (service.try_clone().unwrap(), client.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(std::net::Shutdown::Both);
            });
            std::thread::spawn(move || {
                let mut buf = [0; 65536];
                while let Ok(n @ 1..) = client.read(&mut buf) {
                    let mut data = buf[..n].to_vec();
                    if data.starts_with(b"DELETE ") {
                        let line = String::from_utf8(data).unwrap();
                        let (target, rest) = line.split_once(" HTTP/").unwrap();
                        let path = target.split('?').next().unwrap();
                        data = format!("{path} HTTP/{rest}").into_bytes();
                    }
                    service.write_all(&data).unwrap();
                }
                let _ = service.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    old
}

#[test]
fn drop_changed_folder_of_old_service() {
    let tmp = tempfile::tempdir().unwrap();
    run(tmp.path(), &["db", "init", "-q", "lake"]);
    let (_server, url) = serve(tmp.path());
    drop_while_folder_changes(tmp.path(), &old_service(&url));
}
