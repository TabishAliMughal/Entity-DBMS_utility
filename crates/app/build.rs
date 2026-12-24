fn main() {
    // Windows gives the main thread 1 MB, which deep element trees overflow (Zed reserves 8 MB too).
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
    // Resource 1 is the icon GPUI gives the window.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && let Err(e) = embed_resource::compile("resources/app.rc", embed_resource::NONE).manifest_optional()
    {
        println!("cargo:warning=the icon was not embedded: {e}");
    }
}
