use roomia_plugin_sdk::{Event, Guest, host, settings, timer, types::Value};

struct Hello;

impl Guest for Hello {
    fn init() -> Result<(), String> {
        let name = match settings::get("name") {
            Some(Value::Str(name)) => name,
            _ => "Roomia".to_owned(),
        };
        host::log(host::Level::Info, &format!("Hello, {name}!"));
        timer::set_interval(1_000).map_err(|error| error.to_string())?;
        Ok(())
    }

    fn on_event(event: Event) -> Result<(), String> {
        if let Event::Timer(id) = event {
            timer::clear(id);
            host::log(host::Level::Info, "Hello from the timer!");
        }
        Ok(())
    }

    fn shutdown() {}
}

roomia_plugin_sdk::export!(Hello);
