//! Prints what the backend sees and changes nothing. Addresses are shortened.
#[tokio::main]
async fn main() {
    let (_commands, mut events) = aerotyne_audio::spawn();
    while let Some(event) = events.recv().await {
        use model::AudioEvent::*;
        match event {
            Card(addr, state) => println!("..{} {state:?}", &addr[12..]),
            CardRemoved(addr) => println!("..{} removed", &addr[12..]),
            other => println!("{other:?}"),
        }
    }
}
