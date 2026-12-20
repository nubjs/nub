use super::*;

#[test]
fn entries_read_an_npmrc_as_ini_does() {
    let body = concat!(
        "\u{feff}# comment\r\n",
        "  ; indented comment\n",
        "\n",
        "[section]\n",
        "registry = https://registry.example.com/ # company mirror\n",
        "@acme:registry=https://acme.example.com/npm/;acme\n",
        "cache=C:\\npm\\\n",
        "fetch-retries=5\n",
        "user-agent=\"ua # kept\"\n",
        "_password=a\\#b\\;c\\\\d\\x\n",
        "ignore-scripts # set by CI\n",
        "=no-key\n",
        "tag='unterminated\n",
        "list[]=one\r",
    );
    let got: Vec<(String, String)> = entries(body).collect();
    let want = [
        ("registry", "https://registry.example.com/"),
        ("@acme:registry", "https://acme.example.com/npm/"),
        ("cache", "C:\\npm\\"),
        ("fetch-retries", "5"),
        ("user-agent", "ua # kept"),
        ("_password", "a#b;c\\d\\x"),
        ("ignore-scripts", "true"),
        ("tag", "'unterminated"),
        ("list[]", "one"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()));
    assert_eq!(got, want);
}

#[test]
fn encode_writes_what_decode_reads_back() {
    // ini's own writer escapes `;` and `#` and leaves other backslashes, so a
    // Windows path stays readable.
    assert_eq!(encode("/tmp/npm#cache;x"), "/tmp/npm\\#cache\\;x");
    assert_eq!(encode("C:\\npm\\cache"), "C:\\npm\\cache");
    for value in [
        "plain",
        "",
        "a#b;c",
        "C:\\npm\\",
        "a\\;b",
        "a\\\\#b",
        " padded ",
        "\"quoted\"",
        "'quoted'",
        "\"half",
    ] {
        assert_eq!(
            decode(&encode(value)),
            value,
            "encoded as {}",
            encode(value)
        );
    }
}
