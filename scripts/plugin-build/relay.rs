//! Runs a command in a container without network, and gives it the proxy of `build.py` at
//! `127.0.0.1:3128`. The proxy's socket is the only way out.

use std::{
    env, io,
    net::{Shutdown, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    process::{self, Command},
    thread,
};

fn relay(mut client: TcpStream) -> io::Result<()> {
    let mut proxy = UnixStream::connect("/proxy/socket")?;
    let (mut from, mut to) = (client.try_clone()?, proxy.try_clone()?);
    thread::spawn(move || {
        let _ = io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
    io::copy(&mut proxy, &mut client)?;
    client.shutdown(Shutdown::Both)
}

fn main() -> io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:3128")?;
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            thread::spawn(|| relay(client));
        }
    });
    let mut args = env::args_os().skip(1);
    let status = Command::new(args.next().expect("a command"))
        .args(args)
        .status()?;
    process::exit(status.code().unwrap_or(1));
}
