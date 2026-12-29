//! What redaction has to hide, and what it has to leave alone.
use hub_redact::{clean, scrub};
use serde_json::{Value, json};

/// A small generator (SplitMix64), so that every run checks the same secrets.
struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn text(&mut self, alphabet: &str, len: usize) -> String {
        let chars = alphabet.as_bytes();
        (0..len)
            .map(|_| chars[(self.next() % chars.len() as u64) as usize] as char)
            .collect()
    }
}
const LETTERS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const BASE64: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
/// Base64 that happens to have no `+`, so that it looks most like a path.
const SLASHED: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789/";

/// Any eight characters in a row of a secret that are still there.
fn leaks(out: &str, secret: &str) -> bool {
    secret
        .as_bytes()
        .windows(8)
        .any(|w| out.contains(std::str::from_utf8(w).unwrap()))
}

#[test]
fn planted_secrets_never_survive() {
    let mut r = Random(42);
    let mut checked = 0;
    let mut leaked = vec![];
    for round in 0..1500 {
        let jwt = [
            format!("eyJ{}", r.text(URL, 20)),
            r.text(URL, 60),
            r.text(URL, 43),
        ];
        // Secrets that announce themselves, and those that only look random.
        let known = [
            format!("sk-ant-api03-{}", r.text(URL, 40)),
            format!("sk-proj-{}", r.text(LETTERS, 32)),
            format!("ghp_{}", r.text(LETTERS, 36)),
            format!("AKIA{}", r.text("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567", 16)),
            format!("AIza{}", r.text(URL, 35)),
            format!("xoxb-{}", r.text(LETTERS, 24)),
            jwt.join("."),
        ];
        let bare = [r.text(LETTERS, 40), r.text(SLASHED, 40), r.text(BASE64, 64)];
        for secret in known.iter().chain(&bare) {
            for text in [
                format!("the value is {secret} here"),
                format!("/Users/someone/projects/app/{secret}"),
                format!("https://example.org/api/v1/{secret}/items"),
            ] {
                // As text, in a field, and inside of JSON in a string.
                let raw = match round % 3 {
                    0 => text,
                    1 => json!({"message":{"content":text}}).to_string(),
                    _ => json!({"arguments":json!({"command":text}).to_string()}).to_string(),
                };
                checked += 1;
                if leaks(&clean(&raw), secret) {
                    leaked.push(raw);
                }
            }
        }
        let weak = r.text("abcdefghijklmnopqrstuvwxyz", 10);
        for raw in [
            json!({"password":weak}).to_string(),
            json!({"token":weak}).to_string(),
            json!({"key":"session_token","value":{"stringValue":weak}}).to_string(),
            json!({"client_secret":123_456_789}).to_string(),
            format!("DB_PASSWORD={weak}"),
            format!("export API_TOKEN='{weak}'"),
            format!("postgres://admin:{weak}@db.internal/app"),
            format!("Authorization: Bearer {weak}"),
            format!("Cookie: sid={weak}"),
            format!("-----BEGIN PRIVATE KEY-----\n{weak}\n-----END PRIVATE KEY-----"),
        ] {
            checked += 1;
            let out = clean(&raw);
            if out.contains(&weak) || out.contains("123456789") {
                leaked.push(raw);
            }
        }
    }
    assert!(checked >= 51_782, "only {checked} secrets");
    // Every secret here is made up.
    assert_eq!(leaked, Vec::<String>::new(), "of {checked}");
}
#[test]
fn secrets_that_look_like_paths() {
    for (text, secret) in [
        // The example key of the AWS documentation, which contains slashes.
        (
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        ),
        (
            "/home/user/downloads/Kx9fQ2mZ7pL4vT8nR3bWc6Yd",
            "Kx9fQ2mZ7pL4vT8nR3bWc6Yd",
        ),
        (
            "/a/very/long/path/that/hides/a/token/behind/many/ordinary/words/Kx9fQ2mZ7pL4vT8nR3bW",
            "Kx9fQ2mZ7pL4vT8nR3bW",
        ),
        (
            "services/T0AB12CD3/B0EF45GH6/a1B2c3D4e5F6g7H8i9J0k1L2",
            "a1B2c3D4e5F6g7H8i9J0k1L2",
        ),
        ("qwrtpsdfgh/jklzxcvbnm/mnbvcxzlkj1", "jklzxcvbnm"),
        ("aB2cD3eF4g/H5iJ6kL7mN/8oP9qR0sT1", "H5iJ6kL7mN"),
        ("aB2cD3eF4g\n  H5iJ6kL7mN\n  8oP9qR0sT1", "H5iJ6kL7mN"),
    ] {
        assert!(!clean(text).contains(secret), "{text}");
    }
}
#[test]
fn ordinary_paths_stay() {
    for path in [
        "/Users/someone/Projects/Github/agenthub/crates/hub-store/src/v9.sql",
        "Projects/Github/fearless-tensors-work/ch13/book/src/ch13-smaller-numbers.md",
        "/private/tmp/work-501/-Users-someone-Projects/5c0b789e-93f8-4d3e-9c13-a8d89800aba9/log.txt",
        "~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.48.0/src/runtime/mod.rs",
        "node_modules/@types/react-dom/v18/client/index.d.ts",
        "src/main/java/org/example/HttpServerFactoryImpl.java",
        "tests/unit/integration/test_antigravity_target_logic_2.py",
        "https://github.com/example/project/actions/runs/52501703018/job/12345",
        "blobs/0123456789abcdef0123456789abcdef01234567/results/run2",
        "one/two.rs:12\nthree/four_5.rs:34\nREADME.md",
        "M  crates/hub-cli/src/main.rs\nM  crates/hub-cli/src/doctor2.rs\n?? docs/PLAN3.md",
    ] {
        assert_eq!(clean(path), path);
        let row = json!({"type":"tool_use","input":{"file_path":path}}).to_string();
        assert_eq!(scrub(&row).as_str(), row);
    }
}
#[test]
fn token_counts_and_times_stay() {
    let row = json!({"time":{"created":1_798_522_164_000i64,"firstToken":1_798_522_165_250i64,"completed":2},
        "tokens":{"input":5,"output":7},"max_token":4096,"tokenCount":12,"input_tokens":3,
        "usage":[{"key":"gen_ai.usage.input_tokens","value":{"intValue":"100"}},
            {"key":"firstToken","value":{"intValue":"5"}}]});
    assert_eq!(scrub(&row.to_string()).as_str(), row.to_string());
    for text in [
        "max_tokens=4096 temperature=1",
        "\"input_tokens\": 12, \"output_tokens\": 7",
        "tokens_per_second: 48.5",
        "firstToken=1798522165250",
        "total_tokens: 1_200)",
    ] {
        assert_eq!(clean(text), text);
    }
    // A counter holds numbers. Anything else under such a name may be a secret.
    for raw in [
        json!({"firstToken":"hunter2hunter2"}),
        json!({"firstToken":{"intValue":"hunter2hunter2"}}),
        json!({"token":987_654_321}),
        json!({"key":"token","value":{"intValue":"987654321"}}),
        json!({"password":{"intValue":"987654321"}}),
        Value::from("access_tokens=hunter2hunter2"),
        Value::from("token: 987654321"),
        Value::from("secret_tokens=987654321"),
    ] {
        let out = clean(&raw.to_string());
        assert!(
            !out.contains("hunter2") && !out.contains("987654321"),
            "{out}"
        );
    }
}
