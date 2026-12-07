{ config, ... }:

let
  sutton = config.boreal.users.sutton;
  servesPseudoc =
    name:
    config.systemd.services."boreal-worker-sutton-${name}".environment.BOREAL_EXECUTION_NAMESPACES
    == "pseudoc";
in
{
  assertions =
    map
      (
        name:
        let
          workerWrite = sutton.workers.${name}.permissions.write;
          write = if workerWrite == null then sutton.permissions.write else workerWrite;
        in
        {
          assertion = write == [ "pseudoc" ] && servesPseudoc name;
          message = "${name}/sutton must allow pseudoc to start runs in the pseudoc namespace.";
        }
      )
      [
        "image-download"
        "image-flash"
      ]
    ++ [
      {
        assertion = servesPseudoc "vault";
        message = "Sutton's vault must serve delegated downloads in the pseudoc namespace.";
      }
    ];
}
