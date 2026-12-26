//! A small OpenID provider on 127.0.0.1 with the device login a Lore server
//! sends its users to. It approves a login after a number of polls, so no
//! browser is needed. For tests only: anybody gets in.

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use serde_json::{Value, json};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// What the user is asked to type in the browser.
pub const CODE: &str = "WDJB-MJHT";

pub struct Issuer {
    pub url: String,
    key: EcdsaKeyPair,
    /// Polls answered with "pending" before a login is approved;
    /// `u32::MAX` never approves.
    pending: u32,
    polls: AtomicU32,
    /// Who logs in next.
    user: Mutex<String>,
    /// Seconds an access token is valid.
    life: AtomicU32,
    /// The refresh token that works now, once they are switched on; each
    /// works once.
    refresh: Mutex<Option<u32>>,
    /// How often a token was refreshed.
    pub refreshed: AtomicU32,
}

fn b64(data: &[u8]) -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = c.iter().fold(0u32, |n, b| (n << 8) | *b as u32) << (8 * (3 - c.len()));
        for i in 0..=c.len() {
            out.push(SET[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

impl Issuer {
    pub fn start(port: u16, pending: u32) -> Arc<Issuer> {
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let rng = SystemRandom::new();
        let alg = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        let s = Arc::new(Issuer {
            url: format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port()),
            key: EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap(),
            pending,
            polls: AtomicU32::new(0),
            user: Mutex::new("ann".into()),
            life: AtomicU32::new(3600),
            refresh: Mutex::new(None),
            refreshed: AtomicU32::new(0),
        });
        let s2 = s.clone();
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                let s = s2.clone();
                std::thread::spawn(move || s.answer(c));
            }
        });
        s
    }

    /// The next login is of `name`, with the id "u-<name>".
    #[allow(dead_code)] // The example has one user.
    pub fn set_user(&self, name: &str) {
        *self.user.lock().unwrap() = name.into();
    }

    /// Access tokens live for `seconds` from now on, and come with a refresh
    /// token.
    #[allow(dead_code)]
    pub fn short_lived(&self, seconds: u32) {
        self.life.store(seconds, Ordering::SeqCst);
        *self.refresh.lock().unwrap() = Some(0);
    }

    /// The `[server.auth]` part of a Lore server's configuration.
    pub fn server_config(&self) -> String {
        format!(
            "[server.auth]\njwt_issuer = \"{}\"\njwt_audience = [\"lore-test\"]\n\
             [server.auth.oidc]\nclient_id = \"lore-cli\"\nscopes = [\"openid\", \"profile\"]\n",
            self.url
        )
    }

    fn life(&self) -> u32 {
        self.life.load(Ordering::SeqCst)
    }

    fn token(&self) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let user = self.user.lock().unwrap().clone();
        let head = json!({ "alg": "ES256", "typ": "JWT", "kid": "test" });
        let claims = json!({
            "iss": self.url, "aud": ["lore-test"], "sub": format!("u-{user}"), "name": user,
            "preferred_username": user, "iat": now, "exp": now + self.life() as u64,
            // Where the client may send the token.
            "root_domains": ["127.0.0.1"],
        });
        let text = format!(
            "{}.{}",
            b64(head.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let sig = self
            .key
            .sign(&SystemRandom::new(), text.as_bytes())
            .unwrap();
        format!("{text}.{}", b64(sig.as_ref()))
    }

    fn respond(&self, path: &str, form: &str) -> (u16, Value) {
        let u = &self.url;
        match path {
            "/.well-known/openid-configuration" => (
                200,
                json!({
                    "issuer": u,
                    "authorization_endpoint": format!("{u}/authorize"),
                    "token_endpoint": format!("{u}/token"),
                    "jwks_uri": format!("{u}/keys"),
                    "device_authorization_endpoint": format!("{u}/device_authorization"),
                    "response_types_supported": ["code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["ES256"],
                }),
            ),
            "/keys" => {
                // 0x04, then the two coordinates.
                let p = self.key.public_key().as_ref();
                (
                    200,
                    json!({ "keys": [{
                        "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig",
                        "kid": "test", "x": b64(&p[1..33]), "y": b64(&p[33..65]),
                    }] }),
                )
            }
            "/device_authorization" => {
                self.polls.store(0, Ordering::SeqCst);
                (
                    200,
                    json!({
                        "device_code": "device", "user_code": CODE,
                        "verification_uri": format!("{u}/device"),
                        "expires_in": 600, "interval": 1,
                    }),
                )
            }
            "/token" => {
                let mut refresh = self.refresh.lock().unwrap();
                if form.contains("grant_type=refresh_token") {
                    let good = refresh.map(|n| format!("refresh_token=refresh-{n}"));
                    if !good.is_some_and(|g| form.split('&').any(|p| p == g)) {
                        return (400, json!({ "error": "invalid_grant" }));
                    }
                    self.refreshed.fetch_add(1, Ordering::SeqCst);
                } else if self.polls.fetch_add(1, Ordering::SeqCst) < self.pending {
                    return (400, json!({ "error": "authorization_pending" }));
                }
                let t = self.token();
                let mut answer = json!({
                    "access_token": t, "id_token": t,
                    "token_type": "Bearer", "expires_in": self.life(),
                });
                if let Some(n) = refresh.as_mut() {
                    *n += 1;
                    answer["refresh_token"] = format!("refresh-{n}").into();
                }
                (200, answer)
            }
            _ => (404, json!({ "error": "not_found" })),
        }
    }

    fn answer(&self, mut c: TcpStream) {
        let mut r = BufReader::new(c.try_clone().unwrap());
        let mut first = String::new();
        let _ = r.read_line(&mut first);
        let mut len = 0;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                len = v.trim().parse().unwrap_or(0);
            }
        }
        let mut form = Vec::new();
        let _ = r.take(len).read_to_end(&mut form);
        let path = first.split_whitespace().nth(1).unwrap_or("/");
        let (status, body) = self.respond(path, &String::from_utf8_lossy(&form));
        let body = body.to_string();
        let _ = write!(
            c,
            "HTTP/1.1 {status} -\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}
