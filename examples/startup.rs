//! Checks starting with Windows from the outside: `startup [on|off]`, printing the state before and after.
fn main() {
    let a = std::env::args().nth(1).unwrap_or_default();
    let before = lo::login::on();
    let done = match a.as_str() {
        "on" => Some(lo::login::set(true)),
        "off" => Some(lo::login::set(false)),
        _ => None,
    };
    println!("packaged {} | before {} | set {:?} | after {}", lo::login::packaged(), before, done, lo::login::on());
}
