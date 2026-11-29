//! The service definitions that ship: the .deb's systemd unit must stay the
//! same as install.sh's but for where the binary is.

use std::fs;

#[test]
fn the_deb_unit_is_install_sh_s_unit_for_usr_bin() {
    // The header comments say which file is which; the rest must match.
    let body = |s: &str| -> Vec<String> {
        s.lines()
            .skip_while(|l| l.starts_with('#'))
            .map(str::to_owned)
            .collect()
    };
    let local = fs::read_to_string("packaging/systemd/aule.service").unwrap();
    let deb = fs::read_to_string("packaging/deb/aule.service").unwrap();
    assert!(local.contains("ExecStart=/usr/local/bin/aule "));
    assert!(deb.contains("ExecStart=/usr/bin/aule "));
    assert_eq!(
        body(&local.replace("/usr/local/bin/aule", "/usr/bin/aule")),
        body(&deb)
    );
}
