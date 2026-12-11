# Guest size: vCPUs and RAM (MiB). vCPUs run at host speed; only their number is emulated
# (`cpu-half` in limits.nix is the closest thing to a slower core).
{
  mini = {
    cores = 2;
    memorySize = 2048;
  };
  nano = {
    cores = 1;
    memorySize = 1024;
  };
  sbc = {
    cores = 4;
    memorySize = 2048;
  };
  laptop = {
    cores = 8;
    memorySize = 8192;
  };
  server-s = {
    cores = 4;
    memorySize = 8192;
  };
  server-l = {
    cores = 16;
    memorySize = 32768;
  };
  # Single-node scenarios only; several of these do not fit on most hosts.
  server-xl = {
    cores = 32;
    memorySize = 65536;
  };
}
