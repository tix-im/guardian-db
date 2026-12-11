# One peer behind a NAT router: only it can open connections.


def check_nat() -> None:
    inside, outside = NODES["inside"], NODES["outside"]
    nodes = CFG["nodes"]
    for m in (inside, outside):
        m.execute("pgrep -x iperf3 > /dev/null || iperf3 -s -D")
        m.wait_for_open_port(5201, timeout=30)

    connect = "nc -z -w 3 {} 5201"
    inside.succeed(f"ping -n -c 3 -W 2 {nodes['outside']['data']}")
    inside.succeed(connect.format(nodes["outside"]["data"]))
    # Neither the private address nor the router's public one leads back in.
    for address in (nodes["inside"]["data"], nodes["router"]["addresses"][-1]):
        outside.fail(connect.format(address))


def scenario() -> None:
    check_nat()
    for net in CFG["nets"]:
        with subtest(f"network {net}"):
            net_probe(net)
            p2p_run(net)
