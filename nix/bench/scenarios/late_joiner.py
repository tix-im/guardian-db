# Catch-up of a node that joins after the others have the data. `p2p drive` holds the joiner back; its
# process is already running, so the result excludes start-up.


def joiner(_net: str) -> list[str]:
    return ["--joiner", str(len(peers()) - 1)]


def scenario() -> None:
    for net in CFG["nets"]:
        with subtest(f"network {net}"):
            net_probe(net)
            p2p_run(net, joiner)
