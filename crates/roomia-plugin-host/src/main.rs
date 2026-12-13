use std::env;
use std::io::{self, BufReader, BufWriter};
use std::process::ExitCode;

fn enter_plugin_directory() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next(), args.next()) {
        (None, None, None) => Ok(()),
        (Some(flag), Some(dir), None) if flag == "--plugin" => env::set_current_dir(dir),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected --plugin DIR",
        )),
    }
}

fn main() -> ExitCode {
    let result = enter_plugin_directory().and_then(|()| {
        let input = BufReader::new(io::stdin().lock());
        let output = BufWriter::new(io::stdout().lock());
        roomia_plugin_host::serve(input, output)
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("roomia-plugin-host: {error}");
            ExitCode::FAILURE
        }
    }
}
