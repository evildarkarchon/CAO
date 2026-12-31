//! Reader behaviour: hand-edited extensions (scalar-as-list, `#` comments,
//! UTF-8), UTF-8 BOM files, format errors, lookup, and golden QSettings
//! escape/quoting coverage.

use super::{FormatError, FormatErrorKind, IniFile, Value};

fn keys(ini: &IniFile) -> Vec<&str> {
    ini.entries.iter().map(|entry| entry.key.as_str()).collect()
}

#[test]
fn deviation_12_a_scalar_where_a_list_is_expected_reads_as_one_element() {
    // Qt reads a hand-edited `texturesUnwantedFormats=85` as an empty list.
    let ini = IniFile::parse(b"[Textures]\r\ntexturesUnwantedFormats=85\r\n");

    assert_eq!(
        ini.value("Textures/texturesUnwantedFormats").list_entries(),
        Some(vec![Value::from("85")])
    );
}

#[test]
fn deviation_12_does_not_turn_an_empty_value_into_a_list() {
    let ini = IniFile::parse(b"[Textures]\r\ntexturesUnwantedFormats=\r\n");

    assert_eq!(
        ini.value("Textures/texturesUnwantedFormats").list_entries(),
        Some(Vec::new())
    );
}

#[test]
fn deviation_13_a_hash_line_is_a_comment() {
    // In Qt, `# note` is a line without `=` and sets FormatError, so run setup fails;
    // `#bsaGame=3` is a key named `#bsaGame`.
    let ini = IniFile::parse(
        b"# note: tuned for my setup\r\n[BSA]\r\n  # indented \"quote\r\n#bsaGame=3\r\nbsaGame=4\r\n",
    );

    assert_eq!(ini.format_error(), None);
    assert_eq!(keys(&ini), ["BSA/bsaGame"]);
    assert_eq!(ini.value("BSA/bsaGame").to_i32(), 4);
}

#[test]
fn deviation_13_any_other_line_without_equals_is_still_a_format_error() {
    let ini = IniFile::parse(b"[BSA]\r\nbsaGame=4\r\njust some words\r\nbsaEnabled=true\r\n");

    assert_eq!(
        ini.format_error(),
        Some(&FormatError {
            line: 3,
            kind: FormatErrorKind::MissingEquals
        })
    );
    // The rest of the file is still read.
    assert_eq!(ini.value("BSA/bsaGame").to_i32(), 4);
    assert!(ini.value("BSA/bsaEnabled").to_bool());
}

#[test]
fn deviation_14_utf8_without_a_bom_decodes_as_utf8() {
    // Qt reads these bytes as Latin-1: `userPath` would come out as `CafÃ©`.
    let ini = IniFile::parse("userPath=D:/Café\r\n".as_bytes());

    assert_eq!(ini.value("userPath").to_qstring(), "D:/Café");
}

#[test]
fn deviation_14_invalid_utf8_without_a_bom_decodes_as_latin1() {
    let ini = IniFile::parse(b"userPath=D:/Caf\xe9\r\n");

    assert_eq!(ini.value("userPath").to_qstring(), "D:/Café");
}

#[test]
fn deviation_14_leaves_the_writer_ascii() {
    let mut ini = IniFile::parse("userPath=D:/Café\r\n".as_bytes());
    ini.set("other", "x");

    assert_eq!(
        ini.to_bytes(),
        b"[General]\r\nuserPath=D:/Caf\\xe9\r\nother=x\r\n"
    );
}

#[test]
fn a_utf8_bom_is_skipped_and_selects_utf8() {
    // Qt 5.15 leaves the BOM bytes in its root section: it reports FormatError for
    // this file and reads a header-less first key as `ï»¿profile`.
    let ini = IniFile::parse(
        b"\xef\xbb\xbfprofile=SSE\r\nuserPath=D:/Caf\xc3\xa9\r\n[BSA]\r\nbsaGame=4\r\n",
    );

    assert_eq!(ini.format_error(), None);
    assert_eq!(ini.value("profile").to_qstring(), "SSE");
    assert_eq!(ini.value("userPath").to_qstring(), "D:/Café");
    assert_eq!(ini.value("BSA/bsaGame").to_i32(), 4);
}

#[test]
fn an_unclosed_section_header_is_a_format_error() {
    let ini = IniFile::parse(b"[BSA]\r\nbsaGame=4\r\n\r\n[Meshes\r\nmeshesStream=83\r\n");

    assert_eq!(
        ini.format_error(),
        Some(&FormatError {
            line: 4,
            kind: FormatErrorKind::UnclosedSection
        })
    );
    assert_eq!(
        ini.format_error().unwrap().to_string(),
        "line 4 opens a section with `[` but never closes it with `]`"
    );
    // The rest of the line is used as the section name.
    assert_eq!(ini.value("Meshes/meshesStream").to_u32(), 83);
}

#[test]
fn the_first_format_error_is_the_one_reported() {
    let ini = IniFile::parse(b"oops\r\n[BSA\r\n");

    assert_eq!(ini.format_error().map(|error| error.line), Some(1));
    assert_eq!(
        ini.format_error().unwrap().to_string(),
        "line 1 has no `=` and is not a comment"
    );
}

#[test]
fn a_missing_key_reads_as_qts_invalid_variant() {
    let ini = IniFile::parse(b"[BSA]\r\nbsaGame=4\r\n");
    let missing = ini.value("BSA/bsaEnabled");

    assert_eq!(missing, &Value::Invalid);
    assert!(ini.get("BSA/bsaEnabled").is_none());
    assert!(!missing.to_bool());
    assert_eq!(missing.to_i32(), 0);
    assert_eq!(missing.to_u32(), 0);
    assert_eq!(missing.to_qstring(), "");
    assert_eq!(missing.list_entries(), Some(Vec::new()));
}

#[test]
fn lookup_ignores_case_and_writing_keeps_the_original_case_and_place() {
    let mut ini = IniFile::parse(b"[BSA]\r\nbsaGame=4\r\nbsaEnabled=true\r\n");

    assert!(ini.get("bsa/BSAGAME").is_some());
    assert_eq!(ini.value("bsa/BSAGAME").to_i32(), 4);

    ini.set("BSA/BSAGAME", 5);
    ini.set("bsa/bsaNew", 1);

    assert_eq!(keys(&ini), ["BSA/bsaGame", "BSA/bsaEnabled", "bsa/bsaNew"]);
    // Sections are grouped by exact spelling on write, so the new key, set with a
    // lowercase section, gets a section of its own, and both merge back on read.
    assert_eq!(
        ini.to_bytes(),
        b"[BSA]\r\nbsaGame=5\r\nbsaEnabled=true\r\n\r\n[bsa]\r\nbsaNew=1\r\n"
    );
}

#[test]
fn the_last_duplicate_wins_but_keeps_the_first_place() {
    let ini = IniFile::parse(b"[BSA]\r\nbsaGame=3\r\nbsaEnabled=true\r\nBSAGAME=5\r\n");

    assert_eq!(ini.value("BSA/bsaGame").to_i32(), 5);
    assert_eq!(ini.to_bytes(), b"[BSA]\r\nbsaGame=5\r\nbsaEnabled=true\r\n");
}

#[test]
fn qvariant_conversions_are_lenient() {
    let ini = IniFile::parse(
        b"[T]\r\nyes=True\r\nno=FALSE\r\nword=no\r\nnum= 12 \r\nneg=-3\r\nbad=12abc\r\nbig=4294967296\r\nlist=1, x, 3\r\n",
    );

    assert!(ini.value("T/yes").to_bool());
    assert!(!ini.value("T/no").to_bool());
    // QVariant's toBool is false only for "", "0" and "false".
    assert!(ini.value("T/word").to_bool());
    assert_eq!(ini.value("T/num").to_i32(), 12);
    assert_eq!(ini.value("T/neg").to_i32(), -3);
    assert_eq!(ini.value("T/neg").to_u32(), 0);
    assert_eq!(ini.value("T/bad").to_i32(), 0);
    // to_i32 truncates a 64-bit parse to 32 bits.
    assert_eq!(ini.value("T/big").to_i32(), 0);
    assert_eq!(ini.value("T/big").to_i64(), 4294967296);
    assert_eq!(
        ini.value("T/list").list_entries(),
        Some(vec![Value::from("1"), Value::from("x"), Value::from("3")])
    );
    assert_eq!(ini.value("T/list").to_qstring(), "");
}

#[test]
fn golden_quoting_inline_comments_and_whitespace_rules() {
    let cases: &[(&str, &[u8], Value)] = &[
        (
            "unquoted_spaces_and_tabs_trimmed",
            b"[S]\r\nk =  \t value \t \r\n",
            Value::from("value"),
        ),
        (
            "quoted_spaces_and_tabs_preserved",
            b"[S]\r\nk = \"  \t value \t  \"\r\n",
            Value::from("  \t value \t  "),
        ),
        (
            "inline_semicolon_comment_outside_quotes",
            b"[S]\r\nk=val  ; trailing comment\r\n",
            Value::from("val"),
        ),
        (
            "semicolon_inside_quotes_and_comment_outside",
            b"[S]\r\nk=\"a ; b\" ; real comment\r\n",
            Value::from("a ; b"),
        ),
        (
            "midline_hash_is_literal",
            b"[S]\r\nk=val # kept\r\n",
            Value::from("val # kept"),
        ),
        (
            "comma_inside_quotes_stays_scalar",
            b"[S]\r\nk=\"a, b\"\r\n",
            Value::from("a, b"),
        ),
        (
            "unquoted_commas_split_list_respecting_quotes",
            b"[S]\r\nk= a , \" b, c \" , \t \" d \" \t , e \r\n",
            Value::List(vec![
                Value::from("a"),
                Value::from(" b, c "),
                Value::from(" d "),
                Value::from("e"),
            ]),
        ),
        (
            "equals_inside_quotes",
            b"[S]\r\nk=\"a=b=c\"\r\n",
            Value::from("a=b=c"),
        ),
        (
            "equals_unquoted_in_value",
            b"[S]\r\nk=a=b\r\n",
            Value::from("a=b"),
        ),
        (
            "spaces_after_closing_quote_skipped",
            b"[S]\r\nk=\"a\"   b\r\n",
            Value::from("ab"),
        ),
        (
            "spaces_before_escape_kept_and_after_chopped",
            b"[S]\r\nk=a   \\t   \r\n",
            Value::from("a   \t"),
        ),
        (
            "spaces_and_tabs_around_key_before_equals",
            b"[S]\r\n  \t k \t =v\r\n",
            Value::from("v"),
        ),
    ];

    for (label, raw, expected) in cases {
        let ini = IniFile::parse(raw);
        assert_eq!(ini.format_error(), None, "{label}: unexpected format error");
        assert_eq!(ini.value("S/k"), expected, "{label}");
    }
}

#[test]
fn golden_key_and_section_escapes_and_malformed_percent_fallback() {
    let cases: &[(&str, &[u8], &str, &str)] = &[
        (
            "percent_hex_in_section_and_key",
            b"[My%20Sec%5B1%5D]\r\nkey%3Dname%20%E9=v\r\n",
            "My Sec[1]/key=name é",
            "v",
        ),
        (
            "lowercase_hex_in_percent_and_unicode_escape",
            b"[caf%e9]\r\n%U9375=v\r\n",
            "café/鍵",
            "v",
        ),
        (
            "unicode_bmp_and_astral_surrogates",
            b"[%U65E5%U672C]\r\n%UD83D%UDD11=v\r\n",
            "日本/🔑",
            "v",
        ),
        (
            "backslash_becomes_slash_in_section_and_key",
            b"[Sec\\Sub]\r\na\\b=v\r\n",
            "Sec/Sub/a/b",
            "v",
        ),
        (
            "percent_5c_stays_literal_backslash",
            b"[S]\r\ndir%5Cfile=v\r\n",
            r"S/dir\file",
            "v",
        ),
        (
            "malformed_trailing_percent",
            b"[S]\r\nfoo%=v\r\n",
            "S/foo%",
            "v",
        ),
        (
            "malformed_single_hex_digit",
            b"[S]\r\nfoo%1=v\r\n",
            "S/foo%1",
            "v",
        ),
        (
            "malformed_non_hex_pair",
            b"[S]\r\nfoo%ZZ=v\r\n",
            "S/foo%ZZ",
            "v",
        ),
        (
            "malformed_lowercase_u_unicode_escape",
            b"[S]\r\nfoo%u0041=v\r\n",
            "S/foo%u0041",
            "v",
        ),
        (
            "malformed_short_unicode_escape",
            b"[S]\r\nfoo%U12=v\r\n",
            "S/foo%U12",
            "v",
        ),
        (
            "malformed_non_hex_unicode_escape",
            b"[S]\r\nfoo%UZZZZ=v\r\n",
            "S/foo%UZZZZ",
            "v",
        ),
        (
            "malformed_percent_escapes_in_section_header",
            b"[Sec%ZZ%U12%]\r\nk=v\r\n",
            "Sec%ZZ%U12%/k",
            "v",
        ),
        (
            "lowercase_general_with_spaces_maps_to_root",
            b"[  general  ]\r\nk=v\r\n",
            "k",
            "v",
        ),
        (
            "escaped_general_header_keeps_group",
            b"[%General]\r\nk=v\r\n",
            "General/k",
            "v",
        ),
        (
            "escaped_lowercase_general_keeps_written_case",
            b"[%general]\r\nk=v\r\n",
            "general/k",
            "v",
        ),
        (
            "trimmed_section_and_key_whitespace",
            b"[  BSA  ]\r\n  \t bsaGame \t =4\r\n",
            "BSA/bsaGame",
            "4",
        ),
    ];

    for &(label, raw, expected_key, expected_value) in cases {
        let ini = IniFile::parse(raw);
        assert_eq!(ini.format_error(), None, "{label}: unexpected format error");
        assert_eq!(keys(&ini), [expected_key], "{label}: stored key");
        assert_eq!(
            ini.value(expected_key).to_qstring(),
            expected_value,
            "{label}"
        );
    }

    // Sections differing only in case merge under the first spelling seen.
    let merged = IniFile::parse(b"[BSA]\r\na=1\r\n[bsa]\r\nb=2\r\n");
    assert_eq!(merged.format_error(), None);
    assert_eq!(keys(&merged), ["BSA/a", "BSA/b"]);
    assert_eq!(merged.value("BSA/a").to_qstring(), "1");
    assert_eq!(merged.value("BSA/b").to_qstring(), "2");
}

#[test]
fn golden_backslash_newline_continuations_and_multiline_quoted_values() {
    let cases: &[(&str, &[u8], &str)] = &[
        (
            "continuation_crlf",
            b"[S]\r\nk=hello\\\r\nworld\r\nnext=ok\r\n",
            "helloworld",
        ),
        (
            "continuation_lf",
            b"[S]\nk=hello\\\nworld\nnext=ok\n",
            "helloworld",
        ),
        (
            "continuation_cr",
            b"[S]\rk=hello\\\rworld\rnext=ok\r",
            "helloworld",
        ),
        (
            "continuation_lfcr",
            b"[S]\n\rk=hello\\\n\rworld\n\rnext=ok\n\r",
            "helloworld",
        ),
        (
            "continuation_across_multiple_lines_keeps_inner_spaces",
            b"[S]\r\nk=one \\\r\n  two\\\nthree\r\nnext=ok\r\n",
            "one   twothree",
        ),
        (
            "continuation_inside_quotes_joins_without_newline",
            b"[S]\r\nk=\"hello\\\r\nworld\"\r\nnext=ok\r\n",
            "helloworld",
        ),
        (
            "multiline_quoted_preserves_crlf_and_lf",
            b"[S]\r\nk=\"line1\r\nline2\nline3\"\r\nnext=ok\r\n",
            "line1\r\nline2\nline3",
        ),
        (
            "multiline_quoted_preserves_delimiters_and_semicolon",
            b"[S]\r\nk=\"a=1;b,2\r\nc=3 ; still quoted\"\r\nnext=ok\r\n",
            "a=1;b,2\r\nc=3 ; still quoted",
        ),
    ];

    for &(label, raw, expected) in cases {
        let ini = IniFile::parse(raw);
        assert_eq!(ini.format_error(), None, "{label}: unexpected format error");
        assert_eq!(ini.value("S/k").to_qstring(), expected, "{label}");
        assert_eq!(
            ini.value("S/next").to_qstring(),
            "ok",
            "{label}: following key should parse cleanly"
        );
    }

    // A continuation at EOF ends cleanly, and a malformed line after a
    // multi-line quoted value still reports its 1-based physical line.
    let eof_cont = IniFile::parse(b"[S]\r\nk=abc\\\r\n");
    assert_eq!(eof_cont.format_error(), None);
    assert_eq!(eof_cont.value("S/k").to_qstring(), "abc");

    let after_multiline = IniFile::parse(b"[S]\r\nk=\"line1\r\nline2\r\nline3\"\r\nbad line\r\n");
    assert_eq!(
        after_multiline.format_error(),
        Some(&FormatError {
            line: 5,
            kind: FormatErrorKind::MissingEquals,
        })
    );
    assert_eq!(
        after_multiline.value("S/k").to_qstring(),
        "line1\r\nline2\r\nline3"
    );
}

#[test]
fn golden_octal_hex_and_simple_value_escapes() {
    let cases: &[(&str, &[u8], &str)] = &[
        (
            "all_simple_escapes",
            b"[S]\r\nk=\\a\\b\\f\\n\\r\\t\\v\\\"\\?\\'\\\\\r\n",
            "\x07\x08\x0c\n\r\t\x0b\"?'\\",
        ),
        ("octal_nul", b"[S]\r\nk=a\\0b\r\n", "a\0b"),
        ("octal_single_digit", b"[S]\r\nk=\\7\r\n", "\x07"),
        ("octal_101_ascii_a", b"[S]\r\nk=\\101\r\n", "A"),
        ("octal_377_latin1_max", b"[S]\r\nk=\\377\r\n", "\u{00FF}"),
        (
            "octal_stops_at_non_octal_digits_and_letters",
            b"[S]\r\nk=\\1018\\1019\\101x\r\n",
            "A8A9Ax",
        ),
        (
            "octal_is_greedy_past_three_digits",
            b"[S]\r\nk=\\0101\\400\r\n",
            "A\u{0100}",
        ),
        (
            "greedy_hex_escapes",
            b"[S]\r\nk=\\x41\\xe9\\x00e9\\x3042\r\n",
            "Aééあ",
        ),
        ("hex_stops_at_non_hex", b"[S]\r\nk=\\x41g\r\n", "Ag"),
        (
            "hex_separated_adjacent_hex_digits",
            b"[S]\r\nk=\\xe9\\x61\\x30\r\n",
            "éa0",
        ),
        (
            "hex_utf16_surrogate_pair",
            b"[S]\r\nk=\\xd83d\\xde00\r\n",
            "😀",
        ),
        (
            "hex_unpaired_surrogate_becomes_replacement",
            b"[S]\r\nk=\\xd83d\r\n",
            "\u{FFFD}",
        ),
        (
            "hex_with_non_hex_drops_escape_prefix",
            b"[S]\r\nk=\\xZ\r\n",
            "Z",
        ),
        ("trailing_backslash_x", b"[S]\r\nk=abc\\x\r\n", "abc"),
        ("unknown_escape_dropped", b"[S]\r\nk=a\\qb\r\n", "ab"),
        ("trailing_bare_backslash_at_eof", b"[S]\r\nk=abc\\", "abc"),
    ];

    for &(label, raw, expected) in cases {
        let ini = IniFile::parse(raw);
        assert_eq!(ini.format_error(), None, "{label}: unexpected format error");
        assert_eq!(ini.value("S/k").to_qstring(), expected, "{label}");
    }
}

#[test]
fn golden_at_encodings_and_escaped_at_prefixes() {
    let cases: &[(&str, &[u8], Value)] = &[
        ("invalid", b"[S]\r\nk=@Invalid()\r\n", Value::Invalid),
        (
            "escaped_at_prefix",
            b"[S]\r\nk=@@foo\r\n",
            Value::from("@foo"),
        ),
        (
            "escaped_at_invalid_stays_string",
            b"[S]\r\nk=@@Invalid()\r\n",
            Value::from("@Invalid()"),
        ),
        (
            "triple_at_strips_one",
            b"[S]\r\nk=@@@triple\r\n",
            Value::from("@@triple"),
        ),
        (
            "at_string_with_nul",
            b"[S]\r\nk=@String(a\\0\\x62)\r\n",
            Value::Encoded("@String(a\0b)".to_owned()),
        ),
        (
            "legacy_at_variant_list",
            b"[S]\r\nk=@Variant(\\0\\0\\0\\t\\0\\0\\0\\x1\\0\\0\\0\\x2\\0\\0\\0U)\r\n",
            Value::Encoded("@Variant(\0\0\0\t\0\0\0\x01\0\0\0\x02\0\0\0U)".to_owned()),
        ),
        (
            "at_byte_array",
            b"[S]\r\nk=@ByteArray(abc)\r\n",
            Value::Encoded("@ByteArray(abc)".to_owned()),
        ),
        (
            "at_datetime",
            b"[S]\r\nk=@DateTime(2026)\r\n",
            Value::Encoded("@DateTime(2026)".to_owned()),
        ),
        (
            "at_rect",
            b"[S]\r\nk=@Rect(1 2 3 4)\r\n",
            Value::Encoded("@Rect(1 2 3 4)".to_owned()),
        ),
        (
            "at_size",
            b"[S]\r\nk=@Size(1 2)\r\n",
            Value::Encoded("@Size(1 2)".to_owned()),
        ),
        (
            "at_point",
            b"[S]\r\nk=@Point(3 4)\r\n",
            Value::Encoded("@Point(3 4)".to_owned()),
        ),
        (
            "unknown_at_tag_is_plain_string",
            b"[S]\r\nk=@Foo(bar)\r\n",
            Value::from("@Foo(bar)"),
        ),
        (
            "unclosed_at_variant_is_plain_string",
            b"[S]\r\nk=@Variant(abc\r\n",
            Value::from("@Variant(abc"),
        ),
        (
            "list_with_at_elements",
            b"[S]\r\nk=@Invalid(), @@at, @Rect(1 2 3 4)\r\n",
            Value::List(vec![
                Value::Invalid,
                Value::from("@at"),
                Value::Encoded("@Rect(1 2 3 4)".to_owned()),
            ]),
        ),
    ];

    for (label, raw, expected) in cases {
        let ini = IniFile::parse(raw);
        assert_eq!(ini.format_error(), None, "{label}: unexpected format error");
        assert_eq!(ini.value("S/k"), expected, "{label}");
        if *label == "at_string_with_nul" {
            assert_eq!(ini.value("S/k").to_qstring(), "a\0b");
        }
        if *label == "legacy_at_variant_list" {
            assert_eq!(
                ini.value("S/k").list_entries(),
                Some(vec![Value::from("85")])
            );
        }
    }
}
