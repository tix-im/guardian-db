# cgroup limits put on the measured process with `systemd-run -p KEY=VALUE`, swept within one boot.
# `@DEV@` is replaced by the block device behind /bench/data; IO limits are dropped on tmpfs.
{
  none = { };
  cpu-half = {
    CPUQuota = "50%";
    CPUQuotaPeriodSec = "10ms";
  };
  pod-small = {
    CPUQuota = "200%";
    CPUQuotaPeriodSec = "10ms";
    MemoryMax = "512M";
    MemorySwapMax = "0";
  };
  mem-256m = {
    MemoryMax = "256M";
    MemorySwapMax = "0";
  };
  io-sd = {
    IOReadIOPSMax = "@DEV@ 1500";
    IOWriteIOPSMax = "@DEV@ 500";
    IOReadBandwidthMax = "@DEV@ 90M";
    IOWriteBandwidthMax = "@DEV@ 30M";
  };
}
