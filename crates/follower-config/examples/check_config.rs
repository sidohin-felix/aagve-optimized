fn main() {
    let path = std::env::args().nth(1).expect("path");
    match follower_config::Document::load(&path) {
        Ok(doc) => {
            println!("config OK");
            println!("validator args: {}", doc.validator_args().join(" "));
            println!("shadow store_path: {:?}", doc.shadow.store_path);
            if let Err(e) = doc.shadow.validate() {
                println!("shadow INVALID: {e}");
                std::process::exit(1);
            }
            println!("shadow config OK");
        }
        Err(e) => {
            println!("config INVALID: {e}");
            std::process::exit(1);
        }
    }
}
