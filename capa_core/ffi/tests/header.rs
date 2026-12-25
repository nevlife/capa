//! `include/capa_ffi.h` is written by hand. This keeps it in step with the crate: the same
//! functions, and structs a C compiler lays out as Rust does.

use capa_ffi::*;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::mem::{align_of, offset_of, size_of};
use std::path::{Path, PathBuf};
use std::process::Command;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn header() -> String {
    std::fs::read_to_string(dir().join("include/capa_ffi.h")).expect("the header reads")
}

/// `capa_<name>(` anywhere outside a comment: the header declares no function pointer types.
fn header_functions() -> BTreeSet<String> {
    let mut text = header();
    while let Some(start) = text.find("/*") {
        let end = text[start..]
            .find("*/")
            .map_or(text.len(), |e| start + e + 2);
        text.replace_range(start..end, " ");
    }
    let mut out = BTreeSet::new();
    for (i, _) in text.match_indices("capa_") {
        let name: String = text[i..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if text[i + name.len()..].trim_start().starts_with('(') {
            out.insert(name);
        }
    }
    out
}

fn crate_functions() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for entry in std::fs::read_dir(dir().join("src")).expect("src lists") {
        let text = std::fs::read_to_string(entry.expect("an entry").path()).expect("a source");
        for line in text.lines() {
            if let Some(at) = line.find("extern \"C\" fn capa_") {
                let rest = &line[at + "extern \"C\" fn ".len()..];
                out.insert(rest[..rest.find('(').unwrap_or(rest.len())].to_owned());
            }
        }
    }
    out
}

#[test]
fn the_header_declares_every_function_the_crate_exports() {
    assert_eq!(header_functions(), crate_functions());
}

/// A by-value argument narrower than 32 bits arrives wrong from GCC on aarch64 (the header's
/// preamble), so the header declares none.
#[test]
fn no_argument_is_a_narrow_value() {
    let mut text = header();
    while let Some(start) = text.find("/*") {
        let end = text[start..]
            .find("*/")
            .map_or(text.len(), |e| start + e + 2);
        text.replace_range(start..end, " ");
    }
    let mut bad = Vec::new();
    for (i, _) in text.match_indices("capa_") {
        let rest = &text[i..];
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let Some(args) = rest[name.len()..].trim_start().strip_prefix('(') else {
            continue;
        };
        let args = &args[..args.find(')').unwrap_or(args.len())];
        for arg in args.split(',') {
            let words: Vec<&str> = arg.split_whitespace().collect();
            let narrow = [
                "bool", "char", "short", "int8_t", "uint8_t", "int16_t", "uint16_t",
            ];
            if words.iter().any(|w| narrow.contains(w)) && !arg.contains('*') {
                bad.push(format!("{name}: {}", arg.trim()));
            }
        }
    }
    assert!(bad.is_empty(), "narrow by-value arguments: {bad:?}");
}

macro_rules! layout {
    ($t:ident { $($f:ident),* }) => {
        (stringify!($t), size_of::<$t>(), align_of::<$t>(),
         vec![$((stringify!($f), offset_of!($t, $f))),*])
    };
}

fn compile(lang: &str, std: &str, src: &str, out: &Path) {
    let ok = Command::new("cc")
        .args([
            "-x",
            lang,
            std,
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fsyntax-only",
            "-I",
        ])
        .arg(dir().join("include"))
        .arg(out.join(src))
        .status()
        .expect("cc runs")
        .success();
    assert!(ok, "the header does not compile as {lang}");
}

// One list of every struct and constant, so a new one is added where the others are.
#[allow(clippy::too_many_lines)]
#[test]
fn a_c_compiler_lays_the_structs_out_as_rust_does() {
    let structs = [
        layout!(capa_str { ptr, len }),
        layout!(capa_task { tid, start }),
        layout!(capa_options {
            policy,
            priority,
            cpus,
            cpus_len,
            children
        }),
        layout!(capa_stage {
            node,
            group,
            holds_subscription,
            holds_service,
            name,
            kind,
            external,
            expect_priority,
            match_irq,
            match_process,
            match_arg,
            match_thread,
            children_cpus,
            children_cpus_len,
            opts,
            strict,
            deadline_ms,
            deadline_step_ns,
            deadline_group,
            deadline_group_cpus,
            chain
        }),
        layout!(capa_thread_state {
            policy,
            priority,
            cpus,
            cpus_len,
            reset_on_fork
        }),
        layout!(capa_finding {
            id,
            verdict,
            detail
        }),
        layout!(capa_binding {
            node,
            group,
            name,
            pid,
            tid
        }),
        layout!(capa_scope {
            outer,
            outer_job,
            has_outer_left,
            outer_left,
            has_left,
            left
        }),
        layout!(capa_record_entry {
            node,
            group,
            name,
            pid,
            tid,
            tid_start,
            ask,
            earlier,
            earlier_len
        }),
    ];
    let consts = [
        ("CAPA_OK", capa_status::CAPA_OK as u64),
        (
            "CAPA_INVALID_ARGUMENT",
            capa_status::CAPA_INVALID_ARGUMENT as u64,
        ),
        ("CAPA_FAILED", capa_status::CAPA_FAILED as u64),
        ("CAPA_SYSTEM", capa_status::CAPA_SYSTEM as u64),
        ("CAPA_NONE", CAPA_NONE as u64),
        ("CAPA_MAX_CPUS", u64::from(CAPA_MAX_CPUS)),
    ];
    let mut src = String::from("#include <stddef.h>\n#include \"capa_ffi.h\"\n");
    for (name, size, align, fields) in &structs {
        let _ = writeln!(
            src,
            "_Static_assert(sizeof({name}) == {size}, \"{name} size\");"
        );
        let _ = writeln!(
            src,
            "_Static_assert(_Alignof({name}) == {align}, \"{name} align\");"
        );
        for (f, off) in fields {
            let _ = writeln!(
                src,
                "_Static_assert(offsetof({name}, {f}) == {off}, \"{name}.{f}\");"
            );
        }
    }
    for (name, value) in consts {
        let _ = writeln!(src, "_Static_assert({name} == {value}u, \"{name}\");");
    }
    let out = std::env::temp_dir().join(format!("capa_ffi_header_{}", std::process::id()));
    std::fs::create_dir_all(&out).expect("a scratch directory");
    std::fs::write(out.join("layout.c"), src).expect("the layout check writes");
    std::fs::write(out.join("plain.cpp"), "#include \"capa_ffi.h\"\n").expect("writes");
    compile("c", "-std=c11", "layout.c", &out);
    compile("c++", "-std=c++17", "plain.cpp", &out);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn the_capa_edf_constants_are_the_modules() {
    use capa_core::bind::edf;
    let header = dir().join("../src");
    let src = format!(
        "#include \"capa_edf.h\"\n\
         _Static_assert(CAPA_EDF_GROUPS == {}, \"groups\");\n\
         _Static_assert(CAPA_EDF_TOP_MIN == {}, \"top min\");\n\
         _Static_assert(CAPA_EDF_TOP_MAX == {}, \"top max\");\n\
         _Static_assert(CAPA_EDF_REGISTER == {}u, \"register\");\n\
         _Static_assert(CAPA_EDF_BEGIN == {}u, \"begin\");\n\
         _Static_assert(CAPA_EDF_END == {}u, \"end\");\n\
         _Static_assert(CAPA_EDF_UNREGISTER == {}u, \"unregister\");\n",
        edf::GROUPS,
        edf::TOP_MIN,
        edf::TOP_MAX,
        edf::REGISTER,
        edf::BEGIN,
        edf::END,
        edf::UNREGISTER
    );
    let out = std::env::temp_dir().join(format!("capa_edf_header_{}", std::process::id()));
    std::fs::create_dir_all(&out).expect("a scratch directory");
    std::fs::write(out.join("edf.c"), src).expect("the check writes");
    let ok = Command::new("cc")
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fsyntax-only",
            "-I",
        ])
        .arg(&header)
        .arg(out.join("edf.c"))
        .status()
        .expect("cc runs")
        .success();
    let _ = std::fs::remove_dir_all(&out);
    assert!(ok, "capa_core's capa_edf constants differ from capa_edf.h");
}
