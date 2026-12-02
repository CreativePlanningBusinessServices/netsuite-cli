use crate::error::CliError;
use serde_json::Value;

pub fn print_json(value: &Value, pretty: bool) {
    // `Value`'s `Display` impl is infallible: `{}` is compact JSON, `{:#}` is pretty-printed.
    if pretty {
        println!("{value:#}");
    } else {
        println!("{value}");
    }
}

pub fn print_error(error: &CliError) {
    eprintln!("{}", error.to_json());
}
