# home-manager module: the maitred command, its config, a shim for each command that should
# wait for a slot, and the daemon as a launchd agent.
{ self }:
{ config, lib, pkgs, ... }:
let
  cfg = config.maitred;
  toml = pkgs.formats.toml { };
  package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
  shims = lib.concatMap (resource: resource.shims or [ ]) (lib.attrValues cfg.settings.resources);
  configFile = toml.generate "maitred.toml" cfg.settings;
  shimLink = command: lib.nameValuePair ".local/bin/${command}" {
    source = lib.getExe package;
  };
in
{
  options.maitred = {
    enable = lib.mkEnableOption "maitred, slots for agents' simulators and builds";
    settings = lib.mkOption {
      type = toml.type;
      default = { };
      description = "~/.config/maitred/config.toml; see config.example.toml in the repo.";
    };
  };

  config = lib.mkIf cfg.enable {
    maitred.settings = {
      admission.block_at = lib.mkDefault "warn";
      resources.xcodebuild = {
        capacity = lib.mkDefault 2;
        shims = lib.mkDefault [ "xcodebuild" ];
      };
      resources.ios-sim = {
        capacity = lib.mkDefault 3;
        plugin = lib.mkDefault "${package}/share/maitred/plugins/ios-sim";
        idle_release_minutes = lib.mkDefault 45;
        reconcile = lib.mkDefault false;
      };
      hook = lib.mkDefault [
        {
          pattern = ''\bsimctl\s+(boot|bootstatus|clone|create)\b|\bagent-device\s+(open|boot)\b'';
          resource = "ios-sim";
          mode = "require";
        }
        {
          pattern = ''\bsimctl\b|\bagent-device\b|\bxcodebuild\b.*-destination'';
          resource = "ios-sim";
          mode = "touch";
        }
      ];
    };

    home.packages = [ package ];
    xdg.configFile."maitred/config.toml".source = configFile;
    home.file = lib.listToAttrs (map shimLink shims);

    launchd.agents.maitred = {
      enable = true;
      config = {
        ProgramArguments = [ (lib.getExe package) "daemon" ];
        RunAtLoad = true;
        KeepAlive = true;
        ProcessType = "Interactive";
        # The daemon reads its config once. Naming the file here changes the agent whenever
        # the config does, so a switch restarts the daemon (held slots are forgotten).
        EnvironmentVariables.MAITRED_CONFIG = "${configFile}";
        StandardOutPath = "${config.home.homeDirectory}/Library/Logs/maitred.log";
        StandardErrorPath = "${config.home.homeDirectory}/Library/Logs/maitred.log";
      };
    };
  };
}
