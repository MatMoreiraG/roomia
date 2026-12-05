fn main() {
    match roomia_core::platform::user_terminal() {
        Ok(_) => println!("USER_TERMINAL=ok"),
        Err(error) => println!("USER_TERMINAL=err: {error:#}"),
    }
}
