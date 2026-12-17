//! What Argus can do on each system, in one table.
//!
//! The interface, the host and the answers to AI clients ask `FEATURES`
//! instead of which system they run on, so that a feature is either there
//! everywhere or nowhere. Both columns are written out and checked by every
//! build: a field added for one system cannot be forgotten for the other.
//!
//! Here is only whether there is something. How it looks is the theme's, how
//! it is done the platform modules'.

/// `true` where Argus has it.
#[derive(Clone, Copy, Debug)]
pub struct Features {
    // ---- Acting on other programs ----------------------------------------
    /// Ending a connection of a program that goes on running.
    pub close_connection: bool,
    /// Writing the memory of a process to a file.
    pub memory_dump: bool,
    /// Attaching the debugger the system has registered.
    pub debugger: bool,
    /// Listing the windows of a program, and acting on one.
    pub app_windows: bool,
    /// Telling whose window the pointer is on.
    pub window_picker: bool,
    /// Another process's I/O priority, read and set.
    pub io_priority: bool,
    /// Another process's memory priority, read and set.
    pub memory_priority: bool,
    /// Ending the session of a user.
    pub sign_out: bool,
    /// Starting a program as another user, or with more rights.
    pub run_as: bool,
    /// Choosing when a service starts; without it, it is only on or off.
    pub service_start_types: bool,
    pub delete_service: bool,

    // ---- Argus itself ----------------------------------------------------
    /// Starting with administrator rights every time.
    pub administrator_mode: bool,
    /// The service that works with more rights than Argus.
    pub privileged_service: bool,
    /// Standing in for the system's own task manager.
    pub replace_task_manager: bool,
    /// Finding and installing newer versions.
    pub updates: bool,
    /// Choosing whether prereleases count as newer versions too.
    pub update_channels: bool,
    /// Saying in a notification of the system that there is a newer version.
    pub update_notifications: bool,
    /// Choosing how the icon beside the clock looks and what it opens.
    pub tray_styles: bool,
    /// Choosing what draws the window.
    pub graphics_choice: bool,
    /// Fading the window in and out.
    pub window_motion: bool,

    // ---- Readings --------------------------------------------------------
    pub handle_count: bool,
    /// The kernel's paged and nonpaged pools.
    pub kernel_pools: bool,
    pub integrity_levels: bool,
    /// What a process commits, where that is not its memory once more.
    pub commit_charge: bool,
    /// How much of the GPU's memory a process holds.
    pub process_gpu_memory: bool,
    /// A graphics card with memory of its own.
    pub dedicated_gpu_memory: bool,
    /// Detailed readings for the chip's unified memory and GPU.
    pub unified_memory_details: bool,
    /// A fan that cools a graphics card alone.
    pub gpu_fan: bool,
    pub cpu_voltage: bool,
    /// What a process transfers other than from and to disks.
    pub other_io: bool,
    /// How many transfers of any kind a process has made.
    pub io_requests: bool,
    /// How many of them were from and to disks.
    pub disk_requests: bool,
    /// The most threads, memory in use and address space a process has had.
    pub process_peaks: bool,
    /// Which part of a GPU a process uses the most.
    pub gpu_engines: bool,
}

const WINDOWS: Features = Features {
    close_connection: true,
    memory_dump: true,
    debugger: true,
    app_windows: true,
    window_picker: true,
    io_priority: true,
    memory_priority: true,
    sign_out: true,
    run_as: true,
    service_start_types: true,
    delete_service: true,
    administrator_mode: true,
    privileged_service: true,
    replace_task_manager: true,
    updates: true,
    update_channels: true,
    update_notifications: true,
    tray_styles: true,
    graphics_choice: true,
    window_motion: true,
    handle_count: true,
    kernel_pools: true,
    integrity_levels: true,
    commit_charge: true,
    process_gpu_memory: true,
    dedicated_gpu_memory: true,
    unified_memory_details: false,
    gpu_fan: true,
    cpu_voltage: true,
    other_io: true,
    io_requests: true,
    disk_requests: true,
    process_peaks: true,
    gpu_engines: true,
};

const MACOS: Features = Features {
    // The system has no such call.
    close_connection: false,
    // Takes root, or an entitlement only Apple gives.
    memory_dump: false,
    debugger: false,
    // The system does not tell which process a window is of.
    app_windows: false,
    window_picker: false,
    // Only the process itself may ask for and change these.
    io_priority: false,
    memory_priority: false,
    // Another account's takes root; one's own the Apple menu ends.
    sign_out: false,
    // Argus asks for no rights beyond the user's.
    run_as: false,
    administrator_mode: false,
    privileged_service: false,
    // A job's definition says when launchd starts it, and deleting the job
    // is deleting that file, which the startup page lists.
    service_start_types: false,
    delete_service: false,
    // There is nothing to replace.
    replace_task_manager: false,
    updates: true,
    // A prerelease is installed by hand, and updates to the next release.
    update_channels: false,
    // The menu bar item and the window say it.
    update_notifications: false,
    tray_styles: false,
    graphics_choice: false,
    window_motion: false,
    cpu_voltage: false,
    // The chip's graphics cores use the machine's memory, and its fans.
    dedicated_gpu_memory: false,
    unified_memory_details: true,
    gpu_fan: false,
    // The kernel has none of these.
    handle_count: false,
    kernel_pools: false,
    integrity_levels: false,
    commit_charge: false,
    process_gpu_memory: false,
    other_io: false,
    // It counts bytes, and the most of a process's own memory alone.
    io_requests: false,
    disk_requests: false,
    process_peaks: false,
    gpu_engines: false,
};

/// Those of the system this build is for.
pub const FEATURES: Features = if cfg!(target_os = "macos") {
    MACOS
} else {
    WINDOWS
};
