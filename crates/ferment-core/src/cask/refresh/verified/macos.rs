//! Offline Developer ID and typed property-list checks.
use super::{Plan, read_file};
use anyhow::{Context as _, Result, ensure};
use core_foundation::url::CFURL;
use security_framework::os::macos::code_signing::{Flags, SecRequirement, SecStaticCode};
use std::io::Write as _;
use std::process::{Command, Stdio};

fn check_strings(data: &[u8], fields: &[(&str, &str)]) -> Result<()> {
    // A requirement comparing an info key can match an element of an array.
    // Also require each value to be one string, without whitespace trimming.
    for (key, expected) in fields {
        let mut process = Command::new("/usr/bin/plutil")
            .args([
                "-extract", key, "raw", "-expect", "string", "-n", "-o", "-", "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let write = process
            .stdin
            .take()
            .context("open plist pipe")?
            .write_all(data);
        let output = process.wait_with_output()?;
        write?;
        ensure!(
            output.status.success() && output.stdout == expected.as_bytes(),
            "unexpected property-list value"
        );
    }
    Ok(())
}

pub(super) fn verify(plan: &Plan) -> Result<()> {
    let path = plan.app_path();
    let plist = path.join("Contents/Info.plist");
    let data = read_file(&plist, 4 << 20)?;
    let fields = [
        ("CFBundleIdentifier", plan.bundle_id.as_str()),
        ("CFBundleShortVersionString", plan.version.as_str()),
        ("CFBundleVersion", plan.build.as_str()),
    ];
    check_strings(&data, &fields)?;
    // Every interpolation is restricted by Plan::read. Bind the same values
    // to the signed code, including both the code and plist identifiers.
    let mut policy = format!(
        r#"anchor apple generic and identifier "{}" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "{}""#,
        plan.bundle_id, plan.team_id
    );
    for (key, value) in fields {
        policy.push_str(&format!(r#" and info[{key}] = "{value}""#));
    }
    let requirement: SecRequirement = policy.parse().context("create signing requirement")?;
    let url = CFURL::from_path(&path, true).context("invalid application path")?;
    let code =
        SecStaticCode::from_path(&url, Flags::NONE).context("open application for verification")?;
    let flags = Flags::CHECK_ALL_ARCHITECTURES
        | Flags::CHECK_NESTED_CODE
        | Flags::STRICT_VALIDATE
        | Flags::RESTRICT_SYMLINKS
        | Flags::NO_NETWORK_ACCESS;
    code.check_validity(flags, &requirement)
        .context("application signature or publisher differs")?;
    ensure!(
        read_file(&plist, 4 << 20)? == data,
        "application metadata changed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_top_level_plist_strings() {
        for (value, ok) in [
            ("<string>42</string>", true),
            ("<integer>42</integer>", false),
            ("<string>42 </string>", false),
            ("<array><string>42</string></array>", false),
            ("<dict><key>Build</key><string>42</string></dict>", false),
        ] {
            let xml =
                format!(r#"<plist version="1.0"><dict><key>Build</key>{value}</dict></plist>"#);
            assert_eq!(
                check_strings(xml.as_bytes(), &[("Build", "42")]).is_ok(),
                ok,
                "{value}"
            );
        }
    }
}
