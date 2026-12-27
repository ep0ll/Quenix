use crate::ref_parser::nix_quote;

/// Which flake output category a CLI command is targeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    Package,
    DevShell,
    App,
    Eval,
    Show,
    Check,
}

/// Build the Nix expression that selects a flake output for `kind`, `system`, and `attr_path`,
/// returning JSON suitable for `quenix-eval` (`build`, `shell`, `run`, `install`, `flake show/check`).
pub fn build_output_selector_expr(
    kind: OutputKind,
    system: &str,
    attr_path: &[String],
) -> String {
    match kind {
        OutputKind::Package => {
            let sys = nix_quote(system);
            let pkg_name = attr_path
                .last()
                .map(|s| s.as_str())
                .unwrap_or("default");
            let pkg_name_q = nix_quote(pkg_name);
            let full_lookup = if attr_path.is_empty() {
                format!(
                    r#"if outputs ? packages && outputs.packages ? {sys} && outputs.packages.{sys} ? default
  then outputs.packages.{sys}.default
  else if outputs ? defaultPackage && outputs.defaultPackage ? {sys}
  then outputs.defaultPackage.{sys}
  else throw "flake does not provide packages.{system}.default or defaultPackage.{system}""#
                )
            } else {
                let exact = attr_path_expr("outputs", attr_path);
                let has_exact = attr_has_expr("outputs", attr_path);
                let pkg_path: Vec<String> = std::iter::once("packages".to_string())
                    .chain(std::iter::once(system.to_string()))
                    .chain(attr_path.iter().cloned())
                    .collect();
                let leg_path: Vec<String> = std::iter::once("legacyPackages".to_string())
                    .chain(std::iter::once(system.to_string()))
                    .chain(attr_path.iter().cloned())
                    .collect();
                format!(
                    r#"if {has_exact} then {exact}
  else if {} then {}
  else if {} then {}
  else throw "flake output '{}' not found for system {system}""#,
                    attr_has_expr("outputs", &pkg_path),
                    attr_path_expr("outputs", &pkg_path),
                    attr_has_expr("outputs", &leg_path),
                    attr_path_expr("outputs", &leg_path),
                    attr_path.join(".")
                )
            };
            format!(
                r#"let
  __selected = {full_lookup};
  __name = if __selected ? pname then __selected.pname else if __selected ? name then __selected.name else {pkg_name_q};
in builtins.toJSON [ {{ name = __name; out_path = __selected.outPath; drv_path = __selected.drvPath or null; }} ]"#
            )
        }
        OutputKind::DevShell => {
            let sys = nix_quote(system);
            let lookup = if attr_path.is_empty() {
                format!(
                    r#"if outputs ? devShells && outputs.devShells ? {sys} && outputs.devShells.{sys} ? default
  then outputs.devShells.{sys}.default
  else if outputs ? devShell && outputs.devShell ? {sys}
  then outputs.devShell.{sys}
  else throw "flake does not provide devShells.{system}.default or devShell.{system}""#
                )
            } else {
                let exact = attr_path_expr("outputs", attr_path);
                let has_exact = attr_has_expr("outputs", attr_path);
                let ds_path: Vec<String> = std::iter::once("devShells".to_string())
                    .chain(std::iter::once(system.to_string()))
                    .chain(attr_path.iter().cloned())
                    .collect();
                format!(
                    r#"if {has_exact} then {exact}
  else if {} then {}
  else throw "devShell '{}' not found for system {system}""#,
                    attr_has_expr("outputs", &ds_path),
                    attr_path_expr("outputs", &ds_path),
                    attr_path.join(".")
                )
            };
            format!(
                r#"let
  __selected = {lookup};
  __name = if __selected ? name then __selected.name else "dev-shell";
in builtins.toJSON [ {{ name = __name; out_path = __selected.outPath; drv_path = __selected.drvPath or null; }} ]"#
            )
        }
        OutputKind::App => {
            let sys = nix_quote(system);
            let pkg_lookup = if attr_path.is_empty() {
                format!(
                    r#"if outputs ? apps && outputs.apps ? {sys} && outputs.apps.{sys} ? default
  then outputs.apps.{sys}.default
  else if outputs ? defaultApp && outputs.defaultApp ? {sys}
  then outputs.defaultApp.{sys}
  else if outputs ? packages && outputs.packages ? {sys} && outputs.packages.{sys} ? default
  then outputs.packages.{sys}.default
  else if outputs ? defaultPackage && outputs.defaultPackage ? {sys}
  then outputs.defaultPackage.{sys}
  else throw "flake does not provide apps.{system}.default or packages.{system}.default""#
                )
            } else {
                let app_path: Vec<String> = std::iter::once("apps".to_string())
                    .chain(std::iter::once(system.to_string()))
                    .chain(attr_path.iter().cloned())
                    .collect();
                let pkg_path: Vec<String> = std::iter::once("packages".to_string())
                    .chain(std::iter::once(system.to_string()))
                    .chain(attr_path.iter().cloned())
                    .collect();
                let leg_path: Vec<String> = std::iter::once("legacyPackages".to_string())
                    .chain(std::iter::once(system.to_string()))
                    .chain(attr_path.iter().cloned())
                    .collect();
                format!(
                    r#"if {} then {}
  else if {} then {}
  else if {} then {}
  else throw "flake app or package '{}' not found for system {system}""#,
                    attr_has_expr("outputs", &app_path),
                    attr_path_expr("outputs", &app_path),
                    attr_has_expr("outputs", &pkg_path),
                    attr_path_expr("outputs", &pkg_path),
                    attr_has_expr("outputs", &leg_path),
                    attr_path_expr("outputs", &leg_path),
                    attr_path.join(".")
                )
            };
            format!(
                r#"let
  __selected = {pkg_lookup};
  __program = if __selected ? type && __selected.type == "app" && __selected ? program
    then __selected.program
    else "";
  __out = if __program != "" then __program else __selected.outPath;
  __name = if __selected ? pname then __selected.pname else if __selected ? name then __selected.name else "app";
in builtins.toJSON [ {{ name = __name; out_path = __out; drv_path = __selected.drvPath or null; }} ]"#
            )
        }
        OutputKind::Eval => {
            if attr_path.is_empty() {
                "outputs".to_string()
            } else {
                attr_path_expr("outputs", attr_path)
            }
        }
        OutputKind::Show => r#"let
  __keysOf = set: if builtins.isAttrs set then builtins.attrNames set else [];
  __perSys = name:
    if outputs ? ${name} && builtins.isAttrs outputs.${name}
    then builtins.listToAttrs (map (sys: {
      name = sys;
      value = __keysOf outputs.${name}.${sys};
    }) (builtins.attrNames outputs.${name}))
    else {};
in builtins.toJSON {
  description = __flake.description or null;
  outputs = {
    packages = __perSys "packages";
    devShells = __perSys "devShells";
    apps = __perSys "apps";
    checks = __perSys "checks";
    nixosConfigurations = __keysOf (outputs.nixosConfigurations or {});
    darwinConfigurations = __keysOf (outputs.darwinConfigurations or {});
    homeConfigurations = __keysOf (outputs.homeConfigurations or {});
    overlays = __keysOf (outputs.overlays or {});
    nixosModules = __keysOf (outputs.nixosModules or {});
    templates = __keysOf (outputs.templates or {});
    formatter = __keysOf (outputs.formatter or {});
    other = builtins.filter (k: !(builtins.elem k [
      "packages" "devShells" "apps" "checks"
      "nixosConfigurations" "darwinConfigurations" "homeConfigurations"
      "overlays" "nixosModules" "templates" "formatter"
    ])) (builtins.attrNames outputs);
  };
}"#
        .to_string(),
        OutputKind::Check => {
            let sys = nix_quote(system);
            format!(
                r#"let
  __checks = if outputs ? checks && outputs.checks ? {sys} then outputs.checks.{sys} else {{}};
  __names = builtins.attrNames __checks;
in builtins.toJSON (map (n: let drv = __checks.${{n}}; in {{ name = n; out_path = drv.outPath; drv_path = drv.drvPath or null; }}) __names)"#
            )
        }
    }
}

/// Generate `a."b"."c"` for safe Nix attribute selection.
pub fn attr_path_expr(root: &str, path: &[String]) -> String {
    let mut out = root.to_string();
    for seg in path {
        out.push('.');
        out.push_str(&nix_quote(seg));
    }
    out
}

/// Generate `a ? "b" && a."b" ? "c"` for safe nested existence checks.
pub fn attr_has_expr(root: &str, path: &[String]) -> String {
    if path.is_empty() {
        return "true".to_string();
    }
    let mut checks = Vec::with_capacity(path.len());
    let mut prefix = root.to_string();
    for seg in path {
        checks.push(format!("{prefix} ? {}", nix_quote(seg)));
        prefix.push('.');
        prefix.push_str(&nix_quote(seg));
    }
    checks.join(" && ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_safe_attr_checks() {
        let p = vec!["packages".to_string(), "aarch64-darwin".to_string(), "my-app".to_string()];
        assert_eq!(
            attr_path_expr("outputs", &p),
            "outputs.\"packages\".\"aarch64-darwin\".\"my-app\""
        );
        assert_eq!(
            attr_has_expr("outputs", &p),
            "outputs ? \"packages\" && outputs.\"packages\" ? \"aarch64-darwin\" && outputs.\"packages\".\"aarch64-darwin\" ? \"my-app\""
        );
    }
}
