fn main() {
    std::process::exit(rustfall_client_core::runner::main(
        rustfall_windows::CLIENT_NAME,
        rustfall_windows::real_backends,
    ));
}
