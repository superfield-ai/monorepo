//! Example: one server-built page in the HTML renderer or in wham, chosen by the first argument.
//! `wham-demo html` prints the HTML. `wham-demo wham` prints the wham blocks the adapter built.
use melt_example_wham_demo::{Demo, Offered, Rendered, View};
use melt_ui::WireMessage;

fn main() {
    let path = std::env::args()
        .nth(2)
        .expect("usage: wham-demo <html|wham> <wire.json> [action-id...]");
    let text = std::fs::read_to_string(&path).expect("read the wire message");
    let msg = WireMessage::from_json(&text).expect("a valid wire message");
    let offered = Offered::from_ids(std::env::args().skip(3));
    let mut demo = Demo::new(msg, offered);
    if std::env::args().nth(1).as_deref() == Some("wham") {
        demo.toggle();
    }
    match demo.render() {
        Ok(Rendered::Html(h)) => println!("{h}"),
        Ok(Rendered::Wham(p)) => println!("{p:#?}"),
        Err(e) => {
            eprintln!("wham refused the page ({e}); the HTML view still renders it");
            assert_eq!(demo.view(), View::Wham);
            std::process::exit(2);
        }
    }
}
