fn main() {
    println!("cargo:rerun-if-changed=seh/seh.c");

    #[cfg(windows)]
    {
        let mut b = cc::Build::new();
        b.file("seh/seh.c");
        b.flag("/utf-8");
        b.compile("wxlink_seh");
        println!("cargo:rustc-link-lib=static=wxlink_seh");
    }
}
