# Which machines exist, how they are wired, and which test script drives them.
#
# scenario    nix/bench/scenarios/<scenario>.py
# p2p         `guardian-bench p2p drive --scenario` values to run
# shaped      "all": every peer shapes its own egress, so a path crosses two access links;
#             or one node name: that node shapes both directions and its peers are unshaped
# nodes.<n>   dataVlans  data-plane VLANs (default [ 1 ]); the first one is eth1
#             hw         hardware profile overriding the scenario's
#             peer       false for infrastructure that runs no guardian-db node
#             reach      data-plane peers this node may talk to (default: all)
#             gateway    node that routes this node's traffic to other data VLANs
let
  peers =
    names:
    builtins.listToAttrs (
      map (name: {
        inherit name;
        value = { };
      }) names
    );
  replicated = {
    scenario = "replication";
    shaped = "all";
    p2p = [
      "propagation"
      "convergence"
    ];
  };
  pair = replicated // {
    nodes = peers [
      "n1"
      "n2"
    ];
  };
  mesh3 = replicated // {
    nodes = peers [
      "n1"
      "n2"
      "n3"
    ];
  };
  spoke = {
    reach = [ "hub" ];
  };
in
{
  single = {
    scenario = "single";
    shaped = "all";
    p2p = [ ];
    nodes = peers [ "n1" ];
  };
  inherit pair mesh3;
  pair-partition = pair // {
    scenario = "partition_heal";
    p2p = [ "partition" ];
  };
  mesh5 = replicated // {
    nodes = peers [
      "n1"
      "n2"
      "n3"
      "n4"
      "n5"
    ];
  };
  mesh3-latejoin = mesh3 // {
    scenario = "late_joiner";
    p2p = [ "late-join" ];
  };
  # The spokes' firewalls enforce the star. `guardian-bench p2p drive` has no notion of a topology
  # and connects every pair, so it fails here until it learns to introduce peers via the hub.
  star4 = replicated // {
    nodes = {
      hub = { };
      s1 = spoke;
      s2 = spoke;
      s3 = spoke;
      s4 = spoke;
    };
  };
  # Only `inside` can open connections. Two NAT'd peers would need a relay.
  nat = replicated // {
    scenario = "nat";
    shaped = "inside";
    nodes = {
      inside = {
        dataVlans = [ 1 ];
        gateway = "router";
      };
      outside = {
        dataVlans = [ 2 ];
        hw = "server-s";
      };
      router = {
        dataVlans = [
          1
          2
        ];
        hw = "nano";
        peer = false;
      };
    };
  };
}
