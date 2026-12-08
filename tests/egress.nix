{
  self,
  pkgs,
}:

let
  fixturePort = 18081;
  fixtureFiles = pkgs.writeTextDir "probe" "egress-fixture\n";
  worker =
    pkgs.runCommand "egress-test-worker"
      {
        outputs = [
          "out"
          "probe"
          "schema"
        ];
      }
      ''
        mkdir -p "$out" "$probe/bin" "$schema"
        ln -s ${pkgs.writeShellScript "idle-worker" "exec ${pkgs.coreutils}/bin/sleep infinity"} "$probe/bin/probe"
        cat > "$schema/schema.yaml" <<'EOF'
        probe:
          workflow: ProbeWorkflow
          description: Egress test worker
          args: []
        EOF
      '';
in
pkgs.testers.runNixOSTest {
  name = "boreal-egress";

  defaults =
    { pkgs, ... }:
    {
      system.stateVersion = "26.05";
      virtualisation.vlans = [ 1 ];
      systemd.services.egress-fixture = {
        wantedBy = [ "multi-user.target" ];
        serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 -m http.server ${toString fixturePort} --directory ${fixtureFiles}";
      };
    };

  nodes.upstream = {
    networking.firewall.allowedTCPPorts = [ fixturePort ];
    services.openssh = {
      enable = true;
      openFirewall = true;
      settings.PermitRootLogin = "prohibit-password";
    };
  };

  nodes.lab =
    {
      config,
      nodes,
      pkgs,
      ...
    }:
    {
      imports = [ self.nixosModules.default ];
      virtualisation.memorySize = 2048;
      environment.systemPackages = with pkgs; [
        curl
        iproute2
        netcat-openbsd
        openssh
      ];

      # The gateway looks up absolute names. Map the approved local name to
      # the lab's VLAN interface, not to an already-invalid loopback address.
      networking.extraHosts = ''
        ${nodes.upstream.networking.primaryIPAddress} fixture.test fixture.test. ssh.test ssh.test. other.test other.test.
        ${config.networking.primaryIPAddress} lab-only.test lab-only.test.
      '';

      boreal = {
        enable = true;
        users = {
          alice.workers.probe = {
            package = worker.probe;
            egress = [
              "http://fixture.test:${toString fixturePort}"
              "ssh://ssh.test"
              "http://lab-only.test:${toString fixturePort}"
            ];
          };
          bob.workers.probe = {
            package = worker.probe;
            egress = [ "http://other.test:${toString fixturePort}" ];
          };
          carol.workers.probe.package = worker.probe;
        };
      };
    };

  testScript =
    { nodes, ... }:
    ''
      import shlex

      def in_worker(owner, command):
          return f"ip netns exec boreal-worker-{owner}-probe {command}"

      start_all()
      upstream.wait_for_unit("egress-fixture.service")
      lab.wait_for_unit("egress-fixture.service")
      lab.wait_for_unit("boreal-egress.service")
      lab.wait_for_unit("boreal-netns-worker-carol-probe.service")
      lab.wait_until_succeeds(
          'pid=$(systemctl show -p MainPID --value boreal-egress.service); '
          'test "$(ps --no-headers -o uid= -p "$pid" | xargs)" = "$(id -u boreal-egress)" && '
          "grep -Eq '^CapEff:[[:space:]]+0+$' /proc/$pid/status",
          timeout=30,
      )

      curl = "curl --disable --silent --show-error --max-time 5"
      proxy = f'{curl} --noproxy "" --proxy http://127.0.0.1:18080'
      direct = f'{curl} --noproxy "*"'
      port = ${toString fixturePort}
      fixture = f"http://fixture.test:{port}/probe"
      other = f"http://other.test:{port}/probe"
      local = f"http://lab-only.test:{port}/probe"
      upstream_ip = "${nodes.upstream.networking.primaryIPAddress}"
      payload = "egress-fixture"

      lab.wait_until_succeeds(f"{direct} --fail http://{upstream_ip}:{port}/probe")
      assert lab.succeed(f"{direct} --fail {local}").strip() == payload

      with subtest("opted-in workers can forward HTTP"):
          forwarded = lab.wait_until_succeeds(in_worker("alice", f"{proxy} --fail {fixture}"), timeout=30)
          assert forwarded.strip() == payload
          assert lab.succeed(in_worker("bob", f"{proxy} --fail {other}")).strip() == payload

      with subtest("OpenSSH can tunnel through CONNECT without disabling host-key verification"):
          upstream.wait_for_open_port(22)
          lab.succeed('ssh-keygen -q -t ed25519 -N "" -f /run/egress-client')
          client_key = shlex.quote(lab.succeed("cat /run/egress-client.pub").strip())
          upstream.succeed("install -d -m 0700 /root/.ssh",
                           f"umask 077; printf '%s\\n' {client_key} > /root/.ssh/authorized_keys")
          host_key = upstream.succeed("cat /etc/ssh/ssh_host_ed25519_key.pub").split()
          known_host = shlex.quote("ssh.test " + " ".join(host_key[:2]))
          lab.succeed(f"printf '%s\\n' {known_host} > /run/egress-known-hosts")
          ssh = ("ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=5 "
                 "-o UserKnownHostsFile=/run/egress-known-hosts -o StrictHostKeyChecking=yes "
                 "-o IdentitiesOnly=yes -i /run/egress-client "
                 "-o 'ProxyCommand=nc -X connect -x 127.0.0.1:18080 %h %p' root@ssh.test")
          assert lab.succeed(in_worker("alice", f"{ssh} 'echo egress-ssh'")).strip() == "egress-ssh"

      with subtest("policies stay private to their worker namespace"):
          status_only = "--output /dev/null --write-out '%{http_code}'"
          assert lab.succeed(in_worker("bob", f"{proxy} {status_only} {fixture}")).strip() == "403"
          lab.fail(in_worker("carol", f"{proxy} {fixture}"))
          lab.fail(f"{proxy} {fixture}")
          lab.fail(in_worker("alice", f"{direct} http://{upstream_ip}:{port}/probe"))

      with subtest("an allowlisted hostname cannot dial a lab interface"):
          response = lab.succeed(in_worker("alice", f"{proxy} --write-out '%{{http_code}}' {local}"))
          assert response.splitlines() == ["destination address blocked", "403"], response
    '';
}
