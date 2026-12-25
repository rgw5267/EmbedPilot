cmake_minimum_required(VERSION 3.20.0)

# Keep module list minimal and explicit so hal_gigadevice dts_root is registered without
# requiring un-fetched west projects. App can also pass ZEPHYR_MODULES via build.ps1.

find_package(Zephyr REQUIRED HINTS $ENV{ZEPHYR_BASE})
project(zephyr_fixture LANGUAGES C)

target_sources(app PRIVATE src/main.c)
# Keep z_impl_k_thread_stack_space_get in ELF symtab even when app code never calls it,
# so task-awareness tools can verify CONFIG_INIT_STACKS=y + CONFIG_THREAD_STACK_INFO=y.
zephyr_ld_options("-Wl,-u,z_impl_k_thread_stack_space_get")
