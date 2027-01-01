fn main() {
    pkg_config::Config::new()
        .exactly_version("0.17.3")
        .probe("libass")
        .expect("libass 0.17.3 development headers/import library required; configure PKG_CONFIG_LIBDIR");
}
