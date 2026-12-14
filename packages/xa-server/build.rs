fn main() {
    println!("cargo:rerun-if-changed=../xa-web/dist");
    println!("cargo:rerun-if-changed=../xa-web/dist/index.html");
}
