fn main() {
    #[cfg(target_os = "xous")]
    {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                fatfs_service::service::run();
            })
            .expect("spawn fatfs service")
            .join()
            .expect("fatfs service exited");
    }
    #[cfg(not(target_os = "xous"))]
    eprintln!("fatfs-service is a Xous service");
}
