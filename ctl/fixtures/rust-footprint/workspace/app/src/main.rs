fn main() {
    let item = footprint_core::make(1, "widget");
    println!("{}", footprint_util::encode(&item));
}
