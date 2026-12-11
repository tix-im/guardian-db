# Pair, mesh and star: propagation latency and convergence time per network profile.


def scenario() -> None:
    for net in CFG["nets"]:
        with subtest(f"network {net}"):
            net_probe(net)
            p2p_run(net)
