#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use atlas_win_space::external_copy::{self, Connection, Dispatch, Intent, State};
    use std::{path::PathBuf, sync::atomic::AtomicBool, time::Instant};
    let mut args = std::env::args_os().skip(1);
    let mode = args.next().expect("mode").into_string().unwrap();
    if mode == "hello" {
        let start = Instant::now();
        println!("hello={:?} us={}", Connection::discover()?.hello(), start.elapsed().as_micros());
        return Ok(());
    }
    let source = PathBuf::from(args.next().expect("source"));
    let dest = PathBuf::from(args.next().expect("destination directory"));
    if mode == "dispatch" {
        let root = PathBuf::from(args.next().expect("pending directory"));
        let start = Instant::now();
        match external_copy::dispatch(&root, vec![source], dest, false, &AtomicBool::new(false)) {
            Dispatch::Native => println!("dispatch=Native us={}", start.elapsed().as_micros()),
            Dispatch::External(intent, outcome) => {
                println!("dispatch={:?} {} {:?} us={}", outcome.state, intent.id, outcome.items, start.elapsed().as_micros());
                if outcome.state != State::Complete || outcome.items.is_empty() {
                    return Err(std::io::Error::other(outcome.detail));
                }
            }
            Dispatch::Blocked(outcome) => println!("dispatch=Blocked {}", outcome.detail),
        }
        return Ok(());
    }
    let mut intent = Intent::new(vec![source], dest, false)?;
    if let Some(id) = args.next() { intent.id = id.into_string().unwrap(); }
    let connection = Connection::discover()?;
    let start = Instant::now();
    let result = match mode.as_str() {
        "submit" => connection.submit(&intent)?,
        "status" => connection.status(&intent)?,
        "cancel" => connection.cancel(&intent)?,
        _ => panic!("invalid mode"),
    };
    println!("{mode}={:?} {} {:?} {} us={}", result.state, intent.id, result.items, result.detail, start.elapsed().as_micros());
    Ok(())
}

#[cfg(not(windows))]
fn main() {}
