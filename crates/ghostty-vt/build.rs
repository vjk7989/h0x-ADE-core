//! Builds libghostty-vt from the pinned Ghostty submodule with Zig.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SOURCES: [&str; 6] = ["src", "build.zig", "build.zig.zon", "include", "pkg", "vendor"];

// Widening without reflow could leave the cursor or viewport pin on a page
// that no longer exists (ghostty-org/ghostty@1b8b3f55b). Until the submodule
// pin has that fix, the build applies it to a copy of the source.
const FAULTY: &str = r#"        const src_rows = page.rows.ptr(page.memory)[0..len];
        const dst_rows = prev_page.rows.ptr(prev_page.memory)[prev_page.size.rows..];
        for (dst_rows, src_rows) |*dst_row, *src_row| {
            prev_page.size.rows += 1;
            copied += 1;
            prev_page.cloneRowFrom(
                page,
                dst_row,
                src_row,
            ) catch {
                // If an error happens, we undo our row copy and break out
                // into creating a new page.
                prev_page.size.rows -= 1;
                copied -= 1;
                break :prev;
            };
        }

        assert(copied == len);
        assert(prev_page.size.rows <= prev_page.capacity.rows);

        // Remap any tracked pins that pointed to rows we just copied to prev.
        const pin_keys = self.tracked_pins.keys();
        for (pin_keys) |p| {
            if (p.node != chunk.node or p.y >= len) continue;
            p.node = prev_node;
            p.y += prev_page.size.rows - len;
"#;
const FIXED: &str = r#"        const prev_start = prev_page.size.rows;
        const src_rows = page.rows.ptr(page.memory)[0..len];
        const dst_rows = prev_page.rows.ptr(prev_page.memory)[prev_start..];
        for (dst_rows, src_rows) |*dst_row, *src_row| {
            prev_page.size.rows += 1;
            prev_page.cloneRowFrom(
                page,
                dst_row,
                src_row,
            ) catch {
                // If an error happens, we undo this row's partial copy
                // and stop. The rows copied so far stay in prev and the
                // rest go into new pages below. The retired row must be
                // left in the default state (see resetRow).
                prev_page.resetRow(dst_row);
                prev_page.size.rows -= 1;
                break;
            };
            copied += 1;
        }

        assert(copied <= len);
        assert(prev_page.size.rows <= prev_page.capacity.rows);

        // Remap any tracked pins that pointed to rows we just copied to
        // prev. This must also run when the copy stopped early, since the
        // loop below only remaps the rows it copies and the source page
        // is destroyed at the end.
        const pin_keys = self.tracked_pins.keys();
        for (pin_keys) |p| {
            if (p.node != chunk.node or p.y >= copied) continue;
            p.node = prev_node;
            p.y += prev_start;
"#;

/// Copies what Zig builds from `from` to `to` and applies the fix there: the
/// submodule stays clean.
fn patched_copy(from: &Path, to: &Path) {
    if to.exists() {
        fs::remove_dir_all(to).unwrap();
    }
    fs::create_dir_all(to).unwrap();
    for path in SOURCES {
        copy_tree(&from.join(path), &to.join(path)).unwrap();
    }
    let file = to.join("src/terminal/PageList.zig");
    let text = fs::read_to_string(&file).unwrap();
    assert!(
        text.matches(FAULTY).count() == 1,
        "the resize fix in build.rs no longer matches vendor/ghostty: if the pin now has ghostty 1b8b3f55b, remove it"
    );
    fs::write(&file, text.replace(FAULTY, FIXED)).unwrap();
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else {
        fs::copy(from, to)?;
    }
    Ok(())
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let src = manifest
        .join("../../vendor/ghostty")
        .canonicalize()
        .expect("vendor/ghostty missing: run `git submodule update --init --depth 1`");
    // Zig is given paths under this one: not Windows' canonical `\\?\` form.
    let src = PathBuf::from(src.to_string_lossy().trim_start_matches(r"\\?\").to_owned());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    for path in SOURCES {
        println!("cargo:rerun-if-changed={}", src.join(path).display());
    }
    println!("cargo:rerun-if-env-changed=ZIG");
    // Cargo runs this again only after a change, so the copy is made afresh.
    let staged = out.join("ghostty");
    patched_copy(&src, &staged);

    let (target, host) = (std::env::var("TARGET").unwrap(), std::env::var("HOST").unwrap());
    let windows = target.contains("windows");
    let mut zig = PathBuf::from(std::env::var("ZIG").unwrap_or_else(|_| "zig".into()));
    // Zig on Windows fails starting its helpers when PATH holds certain links
    // (the folder junctions some installers make): it only
    // needs Windows itself and its own folder.
    let mut clean_path = None;
    if cfg!(windows) {
        zig = which(&zig).unwrap_or_else(|| panic!("{zig:?} not found on PATH (Zig 0.17 required; or set ZIG)"));
        let root = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()));
        clean_path =
            Some(std::env::join_paths([zig.parent().unwrap().to_path_buf(), root.join("System32"), root]).unwrap());
    }
    let mut build = Command::new(&zig);
    // Baseline CPU, never this machine's: h0x-core is copied to other machines
    // (releases, `h0x-core machine add`), whose CPUs may lack this one's features.
    build.current_dir(&staged).args(["build", "-Demit-lib-vt", "-Doptimize=ReleaseFast", "-Dcpu=baseline"]);
    // Zig's packages stay next to the submodule: no second download and no
    // longer paths.
    build.env("ZIG_LOCAL_PKG_DIR", src.join("zig-pkg"));
    // The copy has no `.git`, so git would answer for our repository (and a
    // release tag there stops the build). libghostty-vt's own version is fixed.
    build.arg("-Dversion-string=0.0.0");
    if let Some(path) = clean_path {
        build.env("PATH", path);
    }
    // Only the static library is linked. Ghostty builds the xcframework whenever
    // it finds xcodebuild, and with only the Command Line Tools installed
    // /usr/bin/xcodebuild exists but fails.
    if target.contains("apple") {
        build.arg("-Demit-xcframework=false");
    }
    // Building for another target than this machine (the static musl Linux
    // release), or for Windows (its libc must be named): Zig must build for it too.
    if target != host || windows {
        build.arg(format!("-Dtarget={}", zig_target(&target)));
    }
    let status = build
        .arg("--prefix")
        .arg(out.join("zig-out"))
        .arg("--cache-dir")
        .arg(out.join("zig-cache"))
        .status()
        .unwrap_or_else(|e| panic!("cannot run {zig:?} (Zig 0.17 required): {e}"));
    assert!(status.success(), "zig build of libghostty-vt failed: {status}");

    // Keep only the static archive in the search path so the linker can't pick
    // the shared one. On Windows (MSVC) the static one has its own name.
    let lib = out.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let name = if windows { "ghostty-vt-static.lib" } else { "libghostty-vt.a" };
    std::fs::copy(out.join("zig-out/lib").join(name), lib.join(name)).unwrap();
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=static={}", if windows { "ghostty-vt-static" } else { "ghostty-vt" });
}

/// Cargo's target triple as Zig names it: `x86_64-unknown-linux-musl` ->
/// `x86_64-linux-musl`, `aarch64-apple-darwin` -> `aarch64-macos`,
/// `x86_64-pc-windows-msvc` -> `x86_64-windows-msvc`.
fn zig_target(triple: &str) -> String {
    let arch = triple.split('-').next().unwrap_or("native");
    let os = if triple.contains("apple") {
        "macos"
    } else if triple.contains("windows") {
        "windows"
    } else {
        "linux"
    };
    let abi = ["musl", "gnu", "msvc"].into_iter().find(|abi| triple.ends_with(abi));
    abi.map_or(format!("{arch}-{os}"), |abi| format!("{arch}-{os}-{abi}"))
}

/// A program's full path, as the shell would find it.
fn which(program: &PathBuf) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return Some(program.clone());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| [dir.join(program), dir.join(program).with_extension("exe")])
        .find(|p| p.is_file())
}
