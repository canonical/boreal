{ config, ... }:

let
  sutton = config.boreal.users.sutton;
  environment = name: config.systemd.services."boreal-worker-sutton-${name}".environment;
  servesPseudoc = name: (environment name).BOREAL_EXECUTION_NAMESPACES == "pseudoc";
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
      {
        assertion =
          sutton.vault.grants == {
            image-download = [
              "cachy-list-builds"
              "cachy-download-build"
            ];
          };
        message = "Sutton's vault must grant only the build directory activities to image-download.";
      }
      {
        assertion =
          builtins.fromJSON config.environment.etc."boreal/egress.json".text == {
            sutton-vault = [ "oem-share.canonical.com" ];
          }
          && (environment "vault") ? BOREAL_EGRESS_PROXY
          && !(environment "image-download" ? BOREAL_EGRESS_PROXY)
          && !(environment "image-flash" ? BOREAL_EGRESS_PROXY);
        message = "Only Sutton's vault may use the OEM share's HTTPS egress.";
      }
    ];
}
