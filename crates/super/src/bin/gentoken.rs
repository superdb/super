//! `gentoken`, a port of Go's `cmd/gentoken`: prints an access token
//! signed with a private key, for testing the database service's
//! authentication (`super db serve -auth.enabled`).  The token is Go's
//! byte for byte (see `superdb_service::auth::make_token`).
//!
//! Like Go's, it is a separate program, not a `super` subcommand.  The
//! ztests run it from `super`'s directory on PATH, where cargo puts it.
//! It shares `super`'s ports of Go's `flag` and `charm` packages.

#[allow(dead_code)]
#[path = "../charm.rs"]
mod charm;
#[allow(dead_code)]
#[path = "../goflag.rs"]
mod goflag;
#[allow(dead_code)]
#[path = "../terminal.rs"]
mod terminal;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use charm::{CommandRef, Error, Spec};
use goflag::{DurationValue, FlagSet};

/// 4h, the default expiration.
const FOUR_HOURS: Duration = Duration::from_secs(4 * 3600);

struct Command {
    audience: Rc<RefCell<String>>,
    domain: Rc<RefCell<String>>,
    expiration: Rc<Cell<Duration>>,
    private_key_file: Rc<RefCell<String>>,
    key_id: Rc<RefCell<String>>,
    tenant_id: Rc<RefCell<String>>,
    user_id: Rc<RefCell<String>>,
}

fn new(_: Option<&CommandRef>, fs: &mut FlagSet) -> Result<CommandRef, Error> {
    let audience = fs.string_var("audience", "", "audience claim in generated token");
    let domain = fs.string_var("domain", "", "domain to use to generate token issuer");
    let expiration = Rc::new(Cell::new(FOUR_HOURS));
    fs.var(
        Box::new(DurationValue(expiration.clone())),
        "expiration",
        "expiry duration for generated token",
    );
    let private_key_file = fs.string_var(
        "privatekeyfile",
        "",
        "path of file containing private key (required)",
    );
    let key_id = fs.string_var("keyid", "", "key identifier");
    let tenant_id = fs.string_var("tenantid", "", "tenant ID claim in generated token");
    let user_id = fs.string_var("userid", "", "user ID claim in generated token");
    Ok(Rc::new(Command {
        audience,
        domain,
        expiration,
        private_key_file,
        key_id,
        tenant_id,
        user_id,
    }))
}

impl charm::Command for Command {
    fn run(&self, args: &[String]) -> Result<(), Error> {
        if !args.is_empty() {
            return Err("gentoken takes no arguments".into());
        }
        let key_file = self.private_key_file.borrow();
        if key_file.is_empty() {
            return Err("must specify a keyfile".into());
        }
        let expiration = i64::try_from(self.expiration.get().as_nanos())
            .map_err(|_| "expiration is too long")?;
        let token = superdb_service::auth::generate_access_token(
            &self.key_id.borrow(),
            &key_file,
            expiration,
            &self.audience.borrow(),
            &self.domain.borrow(),
            &self.tenant_id.borrow(),
            &self.user_id.borrow(),
        )
        .map_err(|e| format!("GenerateAccessToken failed: {e}"))?;
        println!("{token}");
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn main() {
    let spec = Spec {
        usage: "gentoken",
        short: "generate access token to test database service auth",
        ..Spec::new("gentoken", new)
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(msg) = spec.exec(&args) {
        eprintln!("{msg}");
        std::process::exit(1);
    }
}
