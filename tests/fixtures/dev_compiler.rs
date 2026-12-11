//! A fake `dx` for integration tests: it reports its arguments and one
//! compiler diagnostic, then stays alive until the runner stops it.
use std::{
    fs,
    io::{self, Write},
    net::{SocketAddr, TcpStream},
    thread,
    time::{Duration, Instant},
};

fn emit(line: &str) {
    println!("{line}");
    io::stdout().flush().expect("compiler output");
}

fn read_frame(stream: &mut TcpStream) -> io::Result<String> {
    let mut length = [0; 4];
    io::Read::read_exact(stream, &mut length)?;
    let mut payload = vec![0; u32::from_be_bytes(length) as usize];
    io::Read::read_exact(stream, &mut payload)?;
    String::from_utf8(payload).map_err(io::Error::other)
}

fn write_frame(stream: &mut TcpStream, payload: &str) -> io::Result<()> {
    stream.write_all(&(payload.len() as u32).to_be_bytes())?;
    stream.write_all(payload.as_bytes())
}

fn capture_source(source: &str) {
    if let Some(path) = std::env::var_os("FAKE_DX_CAPTURE") {
        fs::write(path, source).expect("capture private source");
    }
}

fn serve_live_values() {
    let (Ok(address), Ok(token)) = (
        std::env::var("CRANPOSE_LIVE_ADDRESS"),
        std::env::var("CRANPOSE_LIVE_TOKEN"),
    ) else {
        return;
    };
    let Ok(address) = address.parse::<SocketAddr>() else {
        return;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(2)) else {
        return;
    };
    if write_frame(&mut stream, &token).is_err() {
        return;
    }
    while let Ok(update) = read_frame(&mut stream) {
        if let Some(path) = std::env::var_os("FAKE_DX_VALUES_CAPTURE") {
            if let Err(error) = fs::write(path, &update) {
                eprintln!("capture live values: {error}");
                return;
            }
        }
        if write_frame(&mut stream, r#"{"accepted":true}"#).is_err() {
            return;
        }
    }
}

fn main() {
    if std::env::args().any(|argument| argument == "--version") {
        println!("dx 0.7.10");
        return;
    }
    if let Some(pid) = std::env::var_os("FAKE_DX_PID") {
        fs::write(pid, std::process::id().to_string()).expect("write compiler pid");
    }
    if let Some(arguments) = std::env::var_os("FAKE_DX_ARGS") {
        fs::write(
            arguments,
            std::env::args().skip(1).collect::<Vec<_>>().join("\n"),
        )
        .expect("write compiler arguments");
    }
    let source_path = std::env::current_dir()
        .expect("compiler workspace")
        .join("src/main.rs");
    let mut previous_source = fs::read_to_string(&source_path).ok();
    if let Some(source) = &previous_source {
        capture_source(source);
    }
    thread::spawn(serve_live_values);
    emit(
        r#"{"$message_type":"diagnostic","level":"error","message":"cannot find function broken"}"#,
    );
    if std::env::var_os("FAKE_DX_FAIL").is_some() {
        emit(r#"{"level":"ERROR","message":"Build failed: cannot find function broken"}"#);
        std::process::exit(1);
    }
    emit(r#"{"level":"INFO","message":"Build completed successfully in 1.2s, launching app! 💫"}"#);
    // Stay alive until the runner stops this process.
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Ok(source) = fs::read_to_string(&source_path)
            && previous_source.as_ref() != Some(&source)
        {
            capture_source(&source);
            emit(r#"{"level":"INFO","message":"Hot-patching: src/main.rs"}"#);
            previous_source = Some(source);
        }
        thread::sleep(Duration::from_millis(50));
    }
}
