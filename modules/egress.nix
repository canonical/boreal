{
  borealRustPlatform,
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.boreal;
  inherit (lib) mkIf mkMerge;
  policyPath = "boreal/egress.json";
  proxyPort = "18080";
  proxyAddress = "127.0.0.1:${proxyPort}";
  proxyUrl = "http://${proxyAddress}";
  loopback = "localhost,127.0.0.1,::1";
  service = "boreal-egress.service";

  policy = builtins.listToAttrs (
    lib.concatLists (
      lib.mapAttrsToList (
        owner: user:
        lib.mapAttrsToList (name: worker: lib.nameValuePair "${owner}-${name}" worker.egress) (
          lib.filterAttrs (_: worker: worker.placement.central && worker.egress != [ ]) user.workers
        )
        ++ lib.optional (user.vault != null && user.vault.egress != [ ]) (
          lib.nameValuePair "${owner}-vault" user.vault.egress
        )
      ) cfg.users
    )
  );
  netnsUnits = map (key: "boreal-netns-worker-${key}.service") (builtins.attrNames policy);
in
{
  options.boreal.egressPackage = lib.mkOption {
    type = lib.types.package;
    default = pkgs.callPackage ../packages/egress.nix { rustPlatform = borealRustPlatform; };
    defaultText = lib.literalExpression "pkgs.callPackage ../packages/egress.nix { rustPlatform = borealRustPlatform; }";
    description = "Boreal hostname egress gateway package.";
  };

  config = mkIf cfg.enable (mkMerge [
    {
      assertions = lib.concatLists (
        lib.mapAttrsToList (
          owner: user:
          lib.mapAttrsToList (name: worker: {
            assertion = worker.egress == [ ] || worker.placement.central;
            message = "Worker ${owner}-${name}: egress requires a central placement; peripheral replicas do not use the gateway.";
          }) user.workers
        ) cfg.users
      );
    }
    (mkIf (cfg.role == "central" && policy != { }) {
      assertions = [
        {
          # Temporal also binds inside the worker namespace. Reserve the port
          # regardless of the configured bind address (including wildcards).
          assertion = builtins.match ".*:[+]?0*${proxyPort}" cfg.temporalAddress == null;
          message = "boreal.temporalAddress must not use port ${proxyPort} when Boreal egress is enabled.";
        }
      ];

      environment.etc.${policyPath} = {
        text = builtins.toJSON policy;
        mode = "0400";
        user = "root";
        group = "root";
      };
      users.groups.boreal-egress = { };
      users.users.boreal-egress = {
        isSystemUser = true;
        group = "boreal-egress";
      };

      systemd.services = {
        boreal-egress = {
          description = "Boreal hostname egress gateway";
          wantedBy = [ "multi-user.target" ];
          after = netnsUnits;
          requires = netnsUnits;
          partOf = netnsUnits;
          restartTriggers = [ config.environment.etc.${policyPath}.source ];
          serviceConfig = {
            Type = "exec";
            # Use systemd's default root identity for setup. An explicit User=
            # drops CAP_SETUID before the gateway can lower its own privileges.
            ExecStart = "${lib.getExe cfg.egressPackage} /etc/${policyPath}";
            Restart = "on-failure";
            RestartSec = 2;
            CapabilityBoundingSet = [
              "CAP_SYS_ADMIN"
              "CAP_SETUID"
              "CAP_SETGID"
            ];
            NoNewPrivileges = true;
            PrivateDevices = true;
            PrivateTmp = true;
            ProtectHome = true;
            ProtectSystem = "strict";
            ProtectProc = "invisible";
            ProtectKernelTunables = true;
            RestrictAddressFamilies = [
              "AF_UNIX"
              "AF_INET"
              "AF_INET6"
              "AF_NETLINK"
            ];
            UMask = "0077";
          };
        };
      }
      // lib.mapAttrs' (
        key: _:
        lib.nameValuePair "boreal-worker-${key}" {
          # A failed gateway must not prevent workers (or vaults) from
          # running: their namespaces have no direct route out.
          after = [ service ];
          wants = [ service ];
          environment = lib.mapAttrs (_: lib.mkDefault) {
            http_proxy = proxyUrl;
            https_proxy = proxyUrl;
            HTTP_PROXY = proxyUrl;
            HTTPS_PROXY = proxyUrl;
            no_proxy = loopback;
            NO_PROXY = loopback;
            BOREAL_EGRESS_PROXY = proxyAddress;
          };
        }
      ) policy;
    })
  ]);
}
