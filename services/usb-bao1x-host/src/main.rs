fn main() {
    #[cfg(target_os = "xous")]
    {
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                usb_bao1x_host::xous_service::run();
            })
            .expect("spawn usb host service")
            .join()
            .expect("usb host service exited");
    }
    #[cfg(not(target_os = "xous"))]
    eprintln!("usb-bao1x-host is a Xous service; build with --features sim for the bio-sim runner");
}
