fn main() {
    println!("cargo:rerun-if-changed=release.pub");
    println!("cargo:rerun-if-env-changed=ONEPC_BUILD");
    let build: u64 = std::env::var("ONEPC_BUILD")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .expect("ONEPC_BUILD");
    println!("cargo:rustc-env=ONEPC_BUILD={build}");
    let key = match std::fs::read_to_string("release.pub") {
        Ok(s) => {
            assert!(
                s.len() == 43
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            );
            s
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => panic!("{e}"),
    };
    println!("cargo:rustc-env=ONEPC_KEY={key}");
}
