use std::path::Path;

fn main() {
    for file in ["index.html", "app.js", "style.css"] {
        let abs = Path::new("..").join("..").join("web").join(file);
        println!("cargo:rerun-if-changed={}", abs.display());
    }
}
