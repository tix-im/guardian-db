# Disk classes. `throttle` becomes QEMU `throttling.*` drive options (bytes/s, requests/s);
# `delayMs` becomes a dm-delay target inside the guest.
#
# The delay is what makes these profiles meaningful: an embedded database that fsyncs on commit is
# bounded by flush latency, and QEMU's throttling covers reads and writes but not flushes.
let
  MB = 1000 * 1000;
  MiB = 1024 * 1024;

  disk = {
    kind = "disk";
    sizeMiB = 8192;
    fs = "ext4";
    rotational = false;
    scheduler = "none";
    throttle = { };
    delayMs = {
      read = 0;
      write = 0;
      flush = 0;
    };
  };
  flushDelay = flush: {
    read = 0;
    write = 0;
    inherit flush;
  };

  # Not throttled: as fast as the host's state directory, so only comparable on one host.
  nvme = disk;
in
{
  tmpfs = {
    kind = "tmpfs";
  };

  inherit nvme;
  nvme-xfs = nvme // {
    fs = "xfs";
  };
  nvme-btrfs = nvme // {
    fs = "btrfs";
  };

  sata-ssd = disk // {
    delayMs = flushDelay 1;
    throttle = {
      iops-read = 90000;
      iops-write = 80000;
      bps-read = 550 * MB;
      bps-write = 500 * MB;
    };
  };

  # Cloud network block storage (EBS gp3 baseline): every request pays a round trip.
  gp3 = disk // {
    delayMs = {
      read = 1;
      write = 1;
      flush = 1;
    };
    throttle = {
      iops-total = 3000;
      iops-size = 256 * 1024;
      bps-total = 125 * MiB;
    };
  };

  emmc = disk // {
    sizeMiB = 4096;
    delayMs = flushDelay 2;
    throttle = {
      iops-read = 8000;
      iops-write = 4000;
      bps-read = 250 * MB;
      bps-write = 120 * MB;
    };
  };

  # SD application performance class A1.
  sdcard = disk // {
    sizeMiB = 2048;
    delayMs = flushDelay 5;
    throttle = {
      iops-read = 1500;
      iops-write = 500;
      bps-read = 90 * MB;
      bps-write = 30 * MB;
    };
  };

  hdd = disk // {
    rotational = true;
    scheduler = "mq-deadline";
    delayMs = flushDelay 8;
    throttle = {
      iops-total = 120;
      bps-total = 150 * MB;
    };
  };
}
