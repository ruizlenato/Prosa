use std::path::PathBuf;
use std::sync::OnceLock;

const DEFAULT_AVATAR_SVG: &str = r###"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0.25 2.734375 47.5 44.53125" height="212" width="212" fill="none"><title>default-contact-refreshed</title><path fill="#7C7C7C" d="M24 23q-1.86 0-3.18-1.32T19.5 18.5t1.32-3.18T24 14t3.18 1.32q1.32 1.32 1.32 3.18t-1.32 3.18T24 23m-6.75 10q-.93 0-1.59-.66T15 30.75v-.9q0-.96.5-1.76a3.3 3.3 0 0 1 1.3-1.22 16.7 16.7 0 0 1 3.54-1.3q1.8-.44 3.66-.44t3.66.43 3.54 1.31q.82.42 1.3 1.22t.5 1.76v.9q0 .93-.66 1.59t-1.59.66z"/></svg>"###;

const AVATAR_PNG_SIZE: u32 = 212;

static AVATAR_URI: OnceLock<String> = OnceLock::new();

pub fn default_avatar_uri() -> &'static str {
    AVATAR_URI.get_or_init(|| {
        let path = temp_path("default_avatar.png");
        if !path.exists() {
            render_svg_to(&path, DEFAULT_AVATAR_SVG, AVATAR_PNG_SIZE)
                .expect("failed to render default avatar");
        }
        path_to_file_uri(&path)
    })
}

pub fn path_to_file_uri(path: &std::path::Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_str().expect("path must be valid UTF-8");
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    let forward = s.replace('\\', "/");
    format!("file:///{forward}")
}

const READ_TICK_SVG: &str = r###"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" height="18" width="18" preserveAspectRatio="xMidYMid meet" fill="#53BDEB"><title>wds-ic-read</title><path fill="#53BDEB" d="M14.73 6.01a1 1 0 0 1 1.41-.15l.01.01a1 1 0 0 1 .15 1.41L7.6 18.01a1 1 0 0 1-.73.37h-.05c-.26 0-.52-.11-.71-.3l-4.03-4.09a.99.99 0 0 1 0-1.41.99.99 0 0 1 1.41 0l3.25 3.29 7.99-9.86Zm5.71.12a1 1 0 0 1 1.41-.15h-.01a1 1 0 0 1 .15 1.41l-8.41 10.45a1 1 0 0 1-.73.37h-.05a1 1 0 0 1-.71-.3l-1.36-1.26a.55.55 0 0 1-.02-.81l.56-.68c.21-.2.53-.21.75-.03l.71.58 7.71-9.58Z"></path></svg>"###;

const DELIVERED_TICK_SVG: &str = r###"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" height="18" width="18" preserveAspectRatio="xMidYMid meet" fill="#8696A8"><title>wds-ic-delivered</title><path fill="#8696A8" d="M14.73 6.01a1 1 0 0 1 1.41-.15l.01.01a1 1 0 0 1 .15 1.41L7.6 18.01a1 1 0 0 1-.73.37h-.05c-.26 0-.52-.11-.71-.3l-4.03-4.09a.99.99 0 0 1 0-1.41.99.99 0 0 1 1.41 0l3.25 3.29 7.99-9.86Zm5.71.12a1 1 0 0 1 1.41-.15h-.01a1 1 0 0 1 .15 1.41l-8.41 10.45a1 1 0 0 1-.73.37h-.05a1 1 0 0 1-.71-.3l-1.36-1.26a.55.55 0 0 1-.02-.81l.56-.68c.21-.2.53-.21.75-.03l.71.58 7.71-9.58Z"></path></svg>"###;

const SENT_TICK_SVG: &str = r###"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" height="18" width="18" preserveAspectRatio="xMidYMid meet" fill="#8696A8"><title>wds-ic-sent</title><path fill="#8696A8" d="M16.14 5.86a1 1 0 0 0-1.41.15l-7.99 9.86-3.25-3.29a.99.99 0 0 0-1.41 0 .99.99 0 0 0 0 1.41l4.03 4.09c.19.19.45.3.71.3h.05a1 1 0 0 0 .73-.37l8.7-10.73a1 1 0 0 0-.15-1.41l-.01-.01Z"></path></svg>"###;

const TICK_PNG_SIZE: u32 = 18;

static READ_TICK_URI: OnceLock<String> = OnceLock::new();
static DELIVERED_TICK_URI: OnceLock<String> = OnceLock::new();
static SENT_TICK_URI: OnceLock<String> = OnceLock::new();

pub fn read_tick_uri() -> &'static str {
    READ_TICK_URI.get_or_init(|| {
        let path = temp_path("read_tick.png");
        render_svg_to(&path, READ_TICK_SVG, TICK_PNG_SIZE).expect("failed to render read tick");
        path_to_file_uri(&path)
    })
}

pub fn delivered_tick_uri() -> &'static str {
    DELIVERED_TICK_URI.get_or_init(|| {
        let path = temp_path("delivered_tick.png");
        render_svg_to(&path, DELIVERED_TICK_SVG, TICK_PNG_SIZE).expect("failed to render delivered tick");
        path_to_file_uri(&path)
    })
}

pub fn sent_tick_uri() -> &'static str {
    SENT_TICK_URI.get_or_init(|| {
        let path = temp_path("sent_tick.png");
        render_svg_to(&path, SENT_TICK_SVG, TICK_PNG_SIZE).expect("failed to render sent tick");
        path_to_file_uri(&path)
    })
}

fn temp_path(name: &str) -> PathBuf {
    let mut dir = std::env::temp_dir();
    dir.push("Prosa");
    std::fs::create_dir_all(&dir).expect("failed to create Prosa temp dir");
    dir.push(name);
    dir
}

fn render_svg_to(path: &std::path::Path, svg: &str, size: u32) -> Result<(), Box<dyn std::error::Error>> {
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default(), &usvg::Resolvers::default())?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size)
        .ok_or("failed to allocate pixmap")?;
    resvg::render(&tree, tiny_skia::Transform::default(), &mut pixmap.as_mut());
    let png = pixmap.encode_png()?;
    std::fs::write(path, png)?;
    Ok(())
}
