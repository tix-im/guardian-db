# Replication across a network partition: the driving node drops its own data link for a while. Its
# control connections live on the other VLAN and stay up.


def partition(net: str) -> list[str]:
    return [
        *("--partition-cmd", "bench-netem blackhole"),
        *("--heal-cmd", net_apply_command(net)),
        *("--partition-secs", str(CFG["p2p"]["partitionSecs"])),
    ]


def check_partition(net: str) -> None:
    """The emulated partition itself, in both flavours."""
    cut, other = (NODES[name] for name in peers()[:2])
    data, control = (CFG["nodes"][other.name][plane] for plane in ("data", "control"))
    reachable = "ping -n -c 3 -i 0.3 -W 2 {} > /dev/null"
    for name, start, stop in (
        ("blackhole", lambda: cut.succeed("bench-netem blackhole"), lambda: net_apply(net)),
        ("carrier loss", cut.block, cut.unblock),
    ):
        with subtest(f"partition by {name}"):
            start()
            cut.fail(reachable.format(data))
            cut.succeed(reachable.format(control))
            stop()
            cut.wait_until_succeeds(reachable.format(data), timeout=60)


def scenario() -> None:
    for net in CFG["nets"]:
        with subtest(f"network {net}"):
            net_probe(net)
            check_partition(net)
            p2p_run(net, partition)
