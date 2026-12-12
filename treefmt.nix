{
  projectRootFile = "flake.nix";

  programs = {
    nixfmt = {
      enable = true;
      strict = true;
      indent = 2;
      width = 80;
    };

    rustfmt = {
      enable = true;
    };
  };
}
