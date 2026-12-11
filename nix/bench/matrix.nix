# Every hardware × disk × network × topology cell as a lazy attribute tree:
# `benchVm.<hw>.<disk>.<net>.<topology>`. Only the selected cell is ever evaluated.
#
# The network axis has no effect on `single`.
{
  lib,
  profiles,
  mkBenchTest,
}:
let
  mixed = kind: {
    inherit kind;
    mix = "a";
    args = [
      "--clients"
      "1,4"
    ];
  };
  over = axis: f: lib.mapAttrs (name: _: f name) profiles.${axis};
in
over "hardware" (
  hw:
  over "storage" (
    disk:
    over "network" (
      net:
      over "topologies" (
        topology:
        mkBenchTest {
          name = "${hw}-${disk}-${net}-${topology}";
          inherit hw topology;
          disks = [ disk ];
          nets = lib.optional (topology != "single") net;
          workloads = lib.optionals (topology == "single") (
            map mixed [
              "noop"
              "kv"
              "document"
              "eventlog"
            ]
          );
        }
      )
    )
  )
)
