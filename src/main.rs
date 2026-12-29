fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => font_preview_service::server::main(),
        ["sync"] => font_preview_service::sync::main(),
        ["sync", "--follow"] | ["sync", "--follow", "--offline-ok"] => {
            font_preview_service::follow::main()
        }
        _ => {
            eprintln!(
                "unknown command `{}`; use `sync`, `sync --follow` or no argument to run the server",
                args.join(" ")
            );
            2
        }
    };
    std::process::exit(code);
}
