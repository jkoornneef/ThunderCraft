fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut resources = winres::WindowsResource::new();
        resources.set_icon("assets/thundercraft.ico");
        resources.compile().expect("failed to add ThunderCraft icon to the executable");
    }
}
