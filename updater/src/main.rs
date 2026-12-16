use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use sha2::{Digest, Sha256};

// 磁盘设备：编译期可用 SURE_DISK 指定（如 /dev/mmcblk1）；未指定时自动探测。
// OEC 的 eMMC 是 /dev/mmcblk0，Rock 3C 的 SD 卡是 /dev/mmcblk1。
const SURE_DISK: Option<&str> = option_env!("SURE_DISK");
// 分区号编译期由 SURE_BOOT_PART / SURE_ROOT_PART 决定（默认 1/2，兼容 OEC）。
// RK3588 厂商布局：uboot=1 / recovery=2 / boot=3 / rootfs=4。
const SURE_BOOT_PART: Option<&str> = option_env!("SURE_BOOT_PART");
const SURE_ROOT_PART: Option<&str> = option_env!("SURE_ROOT_PART");

fn cfg_part(v: Option<&str>, dflt: u32) -> u32 {
    v.and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(dflt)
}
fn boot_part() -> u32 {
    cfg_part(SURE_BOOT_PART, 1)
}
fn root_part() -> u32 {
    cfg_part(SURE_ROOT_PART, 2)
}

// /dev/mmcblk1p2 -> /dev/mmcblk1；/dev/sda2 -> /dev/sda
fn strip_partition(dev: &str) -> String {
    if let Some(i) = dev.rfind('p') {
        let tail = &dev[i + 1..];
        if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            return dev[..i].to_string();
        }
    }
    dev.trim_end_matches(|c: char| c.is_ascii_digit()).to_string()
}

fn detect_disk() -> Option<String> {
    // 1) 已挂载的 /boot（supervisor 启动早期把 p1 挂到 /boot）
    if let Ok(mounts) = fs::read_to_string("/proc/mounts") {
        for line in mounts.lines() {
            let mut it = line.split_whitespace();
            let (src, mnt) = match (it.next(), it.next()) {
                (Some(a), Some(b)) => (a, b),
                _ => continue,
            };
            if mnt == "/boot" && src.starts_with("/dev/") {
                return Some(strip_partition(src));
            }
        }
    }
    // 2) 扫描 /dev/mmcblk*，挑出带 root 分区的磁盘
    let suffix = format!("p{}", root_part());
    let mut found: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir("/dev") {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("mmcblk")
                && !name.contains('p')
                && Path::new(&format!("/dev/{name}{suffix}")).exists()
            {
                found.push(format!("/dev/{name}"));
            }
        }
    }
    found.sort();
    found.into_iter().next()
}

fn disk_dev() -> String {
    if let Some(d) = SURE_DISK {
        let d = d.trim();
        if !d.is_empty() {
            return d.to_string();
        }
    }
    detect_disk().unwrap_or_else(|| "/dev/mmcblk0".to_string())
}

// SD/eMMC 的 dwmmc 探测可能晚于 /init 几十毫秒（Rock 3C 实测），
// 挂载前轮询等待分区节点出现。
fn wait_for_disk(timeout_ms: u64) -> Option<String> {
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Some(d) = detect_disk() {
            let part = format!("{d}p{}", root_part());
            if Path::new(&part).exists() {
                return Some(d);
            }
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn disk_name() -> String {
    disk_dev()
        .rsplit('/')
        .next()
        .unwrap_or("mmcblk0")
        .to_string()
}

fn boot_dev() -> String {
    format!("{}p{}", disk_dev(), boot_part())
}
fn root_dev() -> String {
    format!("{}p{}", disk_dev(), root_part())
}
const BOOT_DIR: &str = "/boot";
const NEWROOT: &str = "/newroot";
const P1IMG: &str = "/p1img";
const FW_PATH: &str = "/tmp/firmware.bin";
const P1_STAGE: &str = "/tmp/p1.img";
const BOOTCOUNT: &str = "/boot/updater/bootcount";
const REQUEST: &str = "/boot/updater/update.request";
const INPROGRESS: &str = "/boot/updater/update.inprogress";
const UPDATE_LOG: &str = "/boot/updater/update.log";
// 连续 3 次没能启动系统就自动进更新模式（正常启动由 okvm-boot-ok.service 清零）
const MAX_BOOT_ATTEMPTS: u32 = 3;
// 更新页默认端口：避开 80（one-kvm 的 HTTP→HTTPS 308 会被浏览器永久缓存）
// 可在 p1 的 /boot/updater/web.port 覆盖（sure port <端口>）
const WEB_PORT: u16 = 8087;
const WEB_PORT_FILE: &str = "/boot/updater/web.port";
const HEAD_SIZE: usize = 1024 * 1024;
const MAX_UPLOAD: u64 = 800 * 1024 * 1024;
const LOOP_CTL_GET_FREE: libc::c_ulong = 0x4C82;
const LOOP_SET_FD: libc::c_ulong = 0x4C00;
const LOOP_CLR_FD: libc::c_ulong = 0x4C01;
const UI_HTML: &str = include_str!("ui.html");
const SUPERVISOR_VERSION: &str = env!("CARGO_PKG_VERSION");

fn configured_web_port() -> u16 {
    match fs::read_to_string(WEB_PORT_FILE) {
        Ok(s) => match s.trim().parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => {
                print_console(&format!(
                    "updater: invalid web port {:?}, using {WEB_PORT}",
                    s.trim()
                ));
                WEB_PORT
            }
        },
        Err(_) => WEB_PORT,
    }
}

fn mount(src: &str, target: &str, fstype: &str, flags: libc::c_ulong, data: &str) -> bool {
    let c_src = CString::new(src).unwrap();
    let c_target = CString::new(target).unwrap();
    let c_fstype = CString::new(fstype).unwrap();
    let c_data = CString::new(data).unwrap();
    unsafe {
        libc::mount(
            c_src.as_ptr(),
            c_target.as_ptr(),
            c_fstype.as_ptr(),
            flags,
            c_data.as_ptr() as *const libc::c_void,
        ) == 0
    }
}

fn umount(target: &str) {
    let c = CString::new(target).unwrap();
    unsafe {
        libc::umount(c.as_ptr());
    }
}

fn read_count() -> u32 {
    fs::read_to_string(BOOTCOUNT)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn write_count(n: u32) {
    let _ = fs::create_dir_all("/boot/updater");
    let _ = fs::write(BOOTCOUNT, format!("{n}\n"));
}

fn boot_system() -> Result<(), String> {
    umount(BOOT_DIR);
    if !mount(&root_dev(), NEWROOT, "ext4", 0, "") {
        return Err("mount root failed".into());
    }
    for d in ["dev", "proc", "sys", "run"] {
        let _ = fs::create_dir_all(format!("{NEWROOT}/{d}"));
    }
    mount("devtmpfs", "/newroot/dev", "devtmpfs", 0, "");
    mount("proc", "/newroot/proc", "proc", 0, "");
    mount("sysfs", "/newroot/sys", "sysfs", 0, "");
    mount("tmpfs", "/newroot/run", "tmpfs", 0, "mode=755");

    let root = CString::new(NEWROOT).unwrap();
    if unsafe { libc::chroot(root.as_ptr()) } != 0 {
        return Err("chroot failed".into());
    }
    if std::env::set_current_dir("/").is_err() {
        return Err("chdir / failed".into());
    }
    let err = Command::new("/sbin/init").exec();
    Err(format!("exec /sbin/init failed: {err}"))
}

fn iface_ip() -> Option<String> {
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return None;
        }
        let mut cur = ifap;
        let mut found = None;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let ip = u32::from_be(sin.sin_addr.s_addr);
                if ip != 0 && (ip >> 24) != 127 {
                    let b = ip.to_be_bytes();
                    found = Some(format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]));
                    break;
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
        found
    }
}

fn log_update(msg: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(UPDATE_LOG)
    {
        let _ = writeln!(f, "[+{ts}s] {msg}");
    }
}

fn console_devs() -> Vec<String> {
    // 串口设备按 /proc/cmdline 的 console= 决定（OEC=ttyS2，Rock 3C=ttyFIQ0）
    let mut devs = vec!["/dev/tty1".to_string(), "/dev/ttyS2".to_string()];
    if let Ok(cmd) = fs::read_to_string("/proc/cmdline") {
        for tok in cmd.split_whitespace() {
            if let Some(v) = tok.strip_prefix("console=") {
                let name = v.split(',').next().unwrap_or("");
                if !name.is_empty() {
                    devs.push(format!("/dev/{name}"));
                }
            }
        }
    }
    devs.sort();
    devs.dedup();
    devs
}

fn print_console(msg: &str) {
    println!("{msg}");
    for dev in console_devs() {
        if let Ok(mut f) = OpenOptions::new().write(true).open(&dev) {
            if dev.starts_with("/dev/ttyS") || dev.starts_with("/dev/ttyFIQ") {
                unsafe {
                    let fd = f.as_raw_fd();
                    let mut t: libc::termios = std::mem::zeroed();
                    if libc::tcgetattr(fd, &mut t) == 0 {
                        // 静态 glibc 没有 cfsetispeed/cfsetospeed，直接改 CBAUD
                        t.c_cflag = (t.c_cflag & !(libc::CBAUD as libc::tcflag_t))
                            | (libc::B1500000 as libc::tcflag_t);
                        t.c_ispeed = libc::B1500000 as libc::speed_t;
                        t.c_ospeed = libc::B1500000 as libc::speed_t;
                        libc::tcsetattr(fd, libc::TCSANOW, &t);
                    }
                }
            }
            let _ = writeln!(f, "{msg}");
        }
    }
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut m = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        m[i] = u8::from_str_radix(p, 16).ok()?;
    }
    Some(m)
}

// 固定 MAC 的种子：与 /usr/local/sbin/firmware-mac.sh 相同的回退链。
fn mac_seed() -> Option<String> {
    // 1) SoC serial-number（去空白/NUL；全 0/F 视为未烧录）
    if let Ok(raw) = fs::read_to_string("/proc/device-tree/serial-number") {
        let t: String = raw.chars().filter(|c| !c.is_whitespace() && *c != '\0').collect();
        if !t.is_empty() && !t.chars().all(|c| c == '0' || c == 'F' || c == 'f') {
            return Some(t);
        }
    }
    // 2) eMMC/SD CID
    if let Ok(hosts) = fs::read_dir("/sys/class/mmc_host") {
        for h in hosts.flatten() {
            if let Ok(subs) = fs::read_dir(h.path()) {
                for s in subs.flatten() {
                    if let Ok(t) = fs::read_to_string(s.path().join("cid")) {
                        let t = t.trim().to_string();
                        if !t.is_empty() {
                            return Some(t);
                        }
                    }
                }
            }
        }
    }
    // 3) machine-id
    if let Ok(t) = fs::read_to_string("/etc/machine-id") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    // 4) hostname
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn fixed_mac() -> Option<[u8; 6]> {
    // 1) 系统 rootfs 里的 /etc/firmware-mac-address
    if mount(&root_dev(), NEWROOT, "ext4", libc::MS_RDONLY as libc::c_ulong, "") {
        let p = format!("{NEWROOT}/etc/firmware-mac-address");
        let mac = fs::read_to_string(&p).ok().and_then(|s| parse_mac(&s));
        umount(NEWROOT);
        if mac.is_some() {
            return mac;
        }
    }
    // 2) 按规范 P0-8 / 用户态规范 2.2 的回退链派生（与 firmware-mac.sh 一致）：
    //    SoC serial -> eMMC/SD CID -> machine-id -> hostname
    let cid = mac_seed()?;
    let digest = Sha256::digest(cid.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let suf = &hex[hex.len() - 10..];
    let mut m = [0u8; 6];
    m[0] = 0x02;
    for i in 0..5 {
        m[i + 1] = u8::from_str_radix(&suf[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(m)
}

fn ifreq_for(name: &str) -> libc::ifreq {
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    for (i, b) in name.as_bytes().iter().enumerate() {
        if i >= libc::IFNAMSIZ - 1 {
            break;
        }
        ifr.ifr_name[i] = *b as libc::c_char;
    }
    ifr
}

fn sockaddr_in(ip: [u8; 4]) -> libc::sockaddr {
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as u16;
    sin.sin_addr.s_addr = u32::from_ne_bytes(ip);
    unsafe { std::ptr::read_unaligned(&sin as *const libc::sockaddr_in as *const libc::sockaddr) }
}

fn set_interface_network(ifname: &str, mac: [u8; 6], ip: [u8; 4], mask: [u8; 4]) -> Result<(), String> {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return Err("socket failed".into());
        }
        let mut ifr = ifreq_for(ifname);

        // down
        if libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut ifr) != 0 {
            libc::close(fd);
            return Err("SIOCGIFFLAGS failed".into());
        }
        let mut flags = ifr.ifr_ifru.ifru_flags;
        flags &= !(libc::IFF_UP as i16);
        ifr.ifr_ifru.ifru_flags = flags;
        libc::ioctl(fd, libc::SIOCSIFFLAGS, &mut ifr);

        // MAC
        let mut hw: libc::sockaddr = std::mem::zeroed();
        hw.sa_family = 1; // ARPHRD_ETHER
        for i in 0..6 {
            hw.sa_data[i] = mac[i] as libc::c_char;
        }
        ifr.ifr_ifru.ifru_hwaddr = hw;
        // MAC 已在 setup_network 里设过，这里失败也不影响后面设 IP
        libc::ioctl(fd, libc::SIOCSIFHWADDR, &mut ifr);

        // up
        flags |= libc::IFF_UP as i16;
        ifr.ifr_ifru.ifru_flags = flags;
        libc::ioctl(fd, libc::SIOCSIFFLAGS, &mut ifr);

        // IP + netmask
        ifr.ifr_ifru.ifru_addr = sockaddr_in(ip);
        if libc::ioctl(fd, libc::SIOCSIFADDR, &mut ifr) != 0 {
            libc::close(fd);
            return Err("SIOCSIFADDR failed".into());
        }
        ifr.ifr_ifru.ifru_netmask = sockaddr_in(mask);
        if libc::ioctl(fd, libc::SIOCSIFNETMASK, &mut ifr) != 0 {
            libc::close(fd);
            return Err("SIOCSIFNETMASK failed".into());
        }
        libc::close(fd);
    }
    Ok(())
}

struct DhcpOffer {
    ip: [u8; 4],
    mask: [u8; 4],
    server: [u8; 4],
}

fn build_dhcp(msg_type: u8, xid: u32, mac: [u8; 6], req: Option<(&[u8; 4], &[u8; 4])>) -> Vec<u8> {
    let mut p = vec![0u8; 300];
    p[0] = 1; // BOOTREQUEST
    p[1] = 1; // Ethernet
    p[2] = 6;
    p[4..8].copy_from_slice(&xid.to_be_bytes());
    p[10..12].copy_from_slice(&0x8000u16.to_be_bytes()); // broadcast
    p[28..34].copy_from_slice(&mac);
    p[236..240].copy_from_slice(&[99, 130, 83, 99]);
    let mut o = 240;
    p[o] = 53; p[o + 1] = 1; p[o + 2] = msg_type; o += 3;
    p[o] = 61; p[o + 1] = 7; p[o + 2] = 1;
    p[o + 3..o + 9].copy_from_slice(&mac); o += 9;
    if let Some((ip, srv)) = req {
        p[o] = 50; p[o + 1] = 4; p[o + 2..o + 6].copy_from_slice(ip); o += 6;
        p[o] = 54; p[o + 1] = 4; p[o + 2..o + 6].copy_from_slice(srv); o += 6;
    }
    let host = b"sure-update";
    p[o] = 12; p[o + 1] = host.len() as u8;
    p[o + 2..o + 2 + host.len()].copy_from_slice(host); o += 2 + host.len();
    p[o] = 55; p[o + 1] = 4;
    p[o + 2..o + 6].copy_from_slice(&[1, 3, 6, 51]); o += 6;
    p[o] = 255;
    p
}

fn parse_dhcp(p: &[u8], want: u8) -> Option<DhcpOffer> {
    if p.len() < 240 || p[0] != 2 {
        return None;
    }
    let ip = [p[16], p[17], p[18], p[19]];
    let mut mask = [255, 255, 255, 0];
    let mut server = [0u8; 4];
    let mut mtype = 0u8;
    let mut o = 240;
    while o < p.len() {
        let code = p[o];
        if code == 255 {
            break;
        }
        if code == 0 {
            o += 1;
            continue;
        }
        if o + 1 >= p.len() {
            break;
        }
        let len = p[o + 1] as usize;
        let end = (o + 2 + len).min(p.len());
        let data = &p[o + 2..end];
        match code {
            1 if len >= 4 => mask.copy_from_slice(&data[..4]),
            53 if len >= 1 => mtype = data[0],
            54 if len >= 4 => server.copy_from_slice(&data[..4]),
            _ => {}
        }
        o += 2 + len;
    }
    if mtype == want {
        Some(DhcpOffer { ip, mask, server })
    } else {
        None
    }
}

fn run_dhcp(mac: [u8; 6]) -> Option<DhcpOffer> {
    let sock = match std::net::UdpSocket::bind(std::net::SocketAddr::from(([0, 0, 0, 0], 68))) {
        Ok(s) => s,
        Err(e) => {
            print_console(&format!("updater: dhcp bind :68 failed: {e}"));
            return None;
        }
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
    unsafe {
        let fd = sock.as_raw_fd();
        let ifname = CString::new("eth0").ok()?;
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            ifname.as_ptr() as *const libc::c_void,
            (ifname.as_bytes().len() + 1) as libc::socklen_t,
        );
    }
    let bcast = std::net::SocketAddr::from(([255, 255, 255, 255], 67));
    let mut buf = [0u8; 1500];
    // 交换机/路由器可能在上电后十几秒才回 DHCP；3 次(12s)太短，改成 15 次(约 45s)
    for attempt in 0..15 {
        let xid = ((std::process::id() as u32) ^ 0x4f4b564d) ^ attempt;
        let discover = build_dhcp(1, xid, mac, None);
        match sock.send_to(&discover, bcast) {
            Ok(_) => print_console(&format!("updater: dhcp discover #{} sent", attempt + 1)),
            Err(e) => {
                print_console(&format!("updater: dhcp send failed: {e}"));
                continue;
            }
        }
        let n = match sock.recv_from(&mut buf) {
            Ok((n, _)) => n,
            Err(e) => {
                print_console(&format!("updater: dhcp offer timeout: {e}"));
                continue;
            }
        };
        let offer = match parse_dhcp(&buf[..n], 2) {
            Some(o) => o,
            None => {
                print_console("updater: dhcp reply is not an offer");
                continue;
            }
        };
        print_console(&format!(
            "updater: dhcp offer {}.{}.{}.{}",
            offer.ip[0], offer.ip[1], offer.ip[2], offer.ip[3]
        ));
        let request = build_dhcp(3, xid, mac, Some((&offer.ip, &offer.server)));
        if let Err(e) = sock.send_to(&request, bcast) {
            print_console(&format!("updater: dhcp request failed: {e}"));
            continue;
        }
        let n = match sock.recv_from(&mut buf) {
            Ok((n, _)) => n,
            Err(e) => {
                print_console(&format!("updater: dhcp ack timeout: {e}"));
                continue;
            }
        };
        if let Some(ack) = parse_dhcp(&buf[..n], 5) {
            return Some(ack);
        }
        print_console("updater: dhcp reply is not an ack");
    }
    None
}

fn setup_network() -> Option<String> {
    let mac = match fixed_mac() {
        Some(m) => m,
        None => {
            print_console("updater: no fixed MAC (rootfs file / CID)");
            return None;
        }
    };
    print_console(&format!(
        "okvm-updater: fixed MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    ));
    // 先设一个临时 0.0.0.0/0 让接口起来，DHCP 拿到地址后再设置
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd >= 0 {
            let mut ifr = ifreq_for("eth0");
            if libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut ifr) == 0 {
                let flags = ifr.ifr_ifru.ifru_flags | libc::IFF_UP as i16;
                ifr.ifr_ifru.ifru_flags = flags;
                libc::ioctl(fd, libc::SIOCSIFFLAGS, &mut ifr);
            }
            libc::close(fd);
        }
        // MAC（此时接口 up，先 down 再设）
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd >= 0 {
            let mut ifr = ifreq_for("eth0");
            if libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut ifr) == 0 {
                let mut flags = ifr.ifr_ifru.ifru_flags;
                flags &= !(libc::IFF_UP as i16);
                ifr.ifr_ifru.ifru_flags = flags;
                libc::ioctl(fd, libc::SIOCSIFFLAGS, &mut ifr);
                let mut hw: libc::sockaddr = std::mem::zeroed();
                hw.sa_family = 1;
                for i in 0..6 {
                    hw.sa_data[i] = mac[i] as libc::c_char;
                }
                ifr.ifr_ifru.ifru_hwaddr = hw;
                let r = libc::ioctl(fd, libc::SIOCSIFHWADDR, &mut ifr);
                flags |= libc::IFF_UP as i16;
                ifr.ifr_ifru.ifru_flags = flags;
                libc::ioctl(fd, libc::SIOCSIFFLAGS, &mut ifr);
                if r != 0 {
                    print_console("okvm-updater: set MAC failed");
                }
            }
            libc::close(fd);
        }
    }
    let offer = match run_dhcp(mac) {
        Some(o) => o,
        None => {
            print_console("updater: dhcp failed");
            return None;
        }
    };
    if let Err(e) = set_interface_network("eth0", mac, offer.ip, offer.mask) {
        print_console(&format!("okvm-updater: set IP failed: {e}"));
        return None;
    }
    print_console(&format!(
        "updater: IP set to {}.{}.{}.{}",
        offer.ip[0], offer.ip[1], offer.ip[2], offer.ip[3]
    ));
    Some(format!("{}.{}.{}.{}", offer.ip[0], offer.ip[1], offer.ip[2], offer.ip[3]))
}

// ---------- 整盘镜像解析 / 写入 ----------

#[derive(Clone, Copy, Debug)]
struct Part {
    start: u64, // 字节
    size: u64,  // 字节
}

fn parse_gpt(buf: &[u8], boot_idx: usize, root_idx: usize) -> Result<(Part, Part), String> {
    if buf.len() < 1024 {
        return Err("image header is incomplete".into());
    }
    if buf[510] != 0x55 || buf[511] != 0xAA {
        return Err("not a disk image (no MBR protective signature)".into());
    }
    if &buf[512..520] != b"EFI PART" {
        return Err("not a disk image (no GPT header)".into());
    }
    let entry_lba = u64::from_le_bytes(buf[512 + 72..512 + 80].try_into().unwrap());
    let num = u32::from_le_bytes(buf[512 + 80..512 + 84].try_into().unwrap()) as usize;
    let esz = u32::from_le_bytes(buf[512 + 84..512 + 88].try_into().unwrap()) as usize;
    if num <= boot_idx.max(root_idx) || !(128..=4096).contains(&esz) {
        return Err(format!("invalid GPT partition table ({num} entries, {esz} bytes each)"));
    }
    let base = (entry_lba as usize) * 512;
    if base + 2 * esz > buf.len() {
        return Err("GPT partition table exceeds the image header region".into());
    }
    let part = |i: usize| -> Result<Part, String> {
        let off = base + i * esz;
        let first = u64::from_le_bytes(buf[off + 32..off + 40].try_into().unwrap());
        let last = u64::from_le_bytes(buf[off + 40..off + 48].try_into().unwrap());
        if first == 0 || last < first {
            return Err(format!("partition {} does not exist or is invalid", i + 1));
        }
        Ok(Part {
            start: first * 512,
            size: (last - first + 1) * 512,
        })
    };
    Ok((part(boot_idx)?, part(root_idx)?))
}

fn live_gpt() -> Result<(Part, Part), String> {
    let disk = disk_dev();
    let lbs = fs::read_to_string(format!(
        "/sys/block/{}/queue/logical_block_size",
        disk_name()
    ))
    .ok()
    .and_then(|s| s.trim().parse::<u64>().ok())
    .unwrap_or(0);
    if lbs != 512 {
        return Err(format!("{disk} logical sector size is {lbs}; only 512 is supported"));
    }
    let mut f = File::open(&disk).map_err(|e| format!("open {disk}: {e}"))?;
    let mut buf = vec![0u8; HEAD_SIZE];
    f.read_exact(&mut buf).map_err(|e| format!("read {disk}: {e}"))?;
    parse_gpt(&buf, boot_part() as usize - 1, root_part() as usize - 1)
}

#[derive(Clone)]
struct DeviceInfo {
    model_id: String,
    kernel: String,
    build_id: String,
}

struct PackageMeta {
    standard: String,
    model_id: String,
    kernel: String,
    build_id: String,
    supervisor: String,
}

fn json_get_str(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let i = text.find(&pat)?;
    let rest = &text[i + pat.len()..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn json_get_bool(text: &str, key: &str) -> Option<bool> {
    let pat = format!("\"{key}\"");
    let i = text.find(&pat)?;
    let rest = &text[i + pat.len()..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn read_package_meta(path: &Path) -> Result<PackageMeta, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read package metadata {}: {e}", path.display()))?;
    Ok(PackageMeta {
        standard: json_get_str(&text, "standard").unwrap_or_default(),
        model_id: json_get_str(&text, "model_id").unwrap_or_default(),
        kernel: json_get_str(&text, "kernel").unwrap_or_default(),
        build_id: json_get_str(&text, "build_id").unwrap_or_default(),
        supervisor: json_get_str(&text, "supervisor").unwrap_or_default(),
    })
}

fn read_device_info_mounted() -> Option<DeviceInfo> {
    // 新镜像在 /usr/lib/firmware/，旧镜像（<=v2）在 /usr/lib/one-kvm/
    let text = fs::read_to_string(Path::new(NEWROOT).join("usr/lib/firmware/base.json"))
        .or_else(|_| fs::read_to_string(Path::new(NEWROOT).join("usr/lib/one-kvm/base.json")))
        .ok()?;
    Some(DeviceInfo {
        model_id: json_get_str(&text, "model_id").unwrap_or_default(),
        kernel: json_get_str(&text, "kernel").unwrap_or_default(),
        build_id: json_get_str(&text, "build_id").unwrap_or_default(),
    })
}

fn read_device_info() -> Option<DeviceInfo> {
    if !mount(&root_dev(), NEWROOT, "ext4", libc::MS_RDONLY as libc::c_ulong, "") {
        return None;
    }
    let info = read_device_info_mounted();
    umount(NEWROOT);
    info
}

fn validate_p1_stage(path: &str, device_model: Option<&str>) -> Result<PackageMeta, String> {
    let dev = loop_mount(path, P1IMG)?;
    let res = (|| -> Result<PackageMeta, String> {
        let pkg_path = Path::new(P1IMG).join("updater/package.json");
        let meta = read_package_meta(&pkg_path)
            .map_err(|_| "not a SURE-1 full image (missing updater/package.json)".to_string())?;
        if !meta.standard.starts_with("sure-1") {
            return Err(format!("not a SURE-1 package (standard={:?})", meta.standard));
        }
        if meta.model_id.is_empty() {
            return Err("package is missing model_id".into());
        }
        if let Some(dm) = device_model {
            if !dm.is_empty() && meta.model_id != dm {
                return Err(format!("model mismatch: package {} / device {}", meta.model_id, dm));
            }
        }
        Ok(meta)
    })();
    loop_umount(&dev, P1IMG);
    res
}

#[derive(Clone)]
struct DtbVariant {
    name: String,
    label: String,
    path: String,
    serial: Option<bool>,
}

struct DtbManifest {
    method: String,
    variants: Vec<DtbVariant>,
}

fn read_dtb_manifest() -> DtbManifest {
    let text = fs::read_to_string("/boot/updater/dtb-variants.json").unwrap_or_default();
    let method = json_get_str(&text, "method").unwrap_or_default();
    let mut out = Vec::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find('{') {
        let tail = &rest[i..];
        let Some(end) = tail.find('}') else { break };
        let obj = &tail[..end];
        let name = json_get_str(obj, "name").unwrap_or_default();
        if !name.is_empty() {
            out.push(DtbVariant {
                name,
                label: json_get_str(obj, "label").unwrap_or_default(),
                path: json_get_str(obj, "path").unwrap_or_default(),
                serial: json_get_bool(obj, "serial"),
            });
        }
        rest = &tail[end + 1..];
    }
    DtbManifest { method, variants: out }
}

fn fdt_path_in_line(line: &str) -> Option<String> {
    let t = line.trim_start();
    let token = t.get(..3)?;
    if !token.eq_ignore_ascii_case("fdt") {
        return None;
    }
    let rest = t.get(3..)?;
    if !rest.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    let p = rest.trim();
    if p.is_empty() {
        None
    } else {
        Some(p.to_string())
    }
}

fn fdt_rewrite_line(line: &str, path: &str) -> Option<String> {
    let t = line.trim_start();
    let token = t.get(..3)?;
    if !token.eq_ignore_ascii_case("fdt") {
        return None;
    }
    let rest = t.get(3..)?;
    if !rest.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    let indent_len = line.len() - t.len();
    let lead_ws = rest.len() - rest.trim_start().len();
    Some(format!(
        "{}{}{}{}",
        &line[..indent_len],
        token,
        &rest[..lead_ws],
        path
    ))
}

fn current_fdt() -> Option<String> {
    let text = fs::read_to_string("/boot/extlinux/extlinux.conf").ok()?;
    text.lines().find_map(fdt_path_in_line)
}

fn switch_fdt(path: &str) -> Result<(), String> {
    if !path.starts_with("/dtb/") {
        return Err("invalid DTB path".into());
    }
    let file = Path::new("/boot").join(path.trim_start_matches('/'));
    if !file.is_file() {
        return Err(format!("DTB does not exist: {}", file.display()));
    }
    let conf = Path::new("/boot/extlinux/extlinux.conf");
    let text = fs::read_to_string(conf).map_err(|e| format!("failed to read extlinux: {e}"))?;
    let mut out = String::new();
    let mut done = false;
    for line in text.lines() {
        if let Some(new_line) = fdt_rewrite_line(line, path) {
            out.push_str(&new_line);
            out.push('\n');
            done = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        return Err("no FDT line in extlinux".into());
    }
    let _ = fs::copy(conf, "/boot/extlinux/extlinux.conf.bak");
    let tmp = Path::new("/boot/extlinux/extlinux.conf.tmp");
    fs::write(tmp, out).map_err(|e| format!("failed to write extlinux: {e}"))?;
    fs::rename(tmp, conf).map_err(|e| format!("failed to replace extlinux: {e}"))?;
    sync_blocks();
    Ok(())
}

fn dtb_json() -> Vec<u8> {
    let current = current_fdt().unwrap_or_default();
    let manifest = read_dtb_manifest();
    let items: Vec<String> = manifest
        .variants
        .iter()
        .map(|v| {
            let serial = match v.serial {
                Some(b) => format!(",\"serial\":{b}"),
                None => String::new(),
            };
            format!(
                "{{\"name\":\"{}\",\"label\":\"{}\",\"path\":\"{}\"{}}}",
                json_escape(&v.name),
                json_escape(&v.label),
                json_escape(&v.path),
                serial
            )
        })
        .collect();
    format!(
        "{{\"current\":\"{}\",\"variants\":[{}]}}",
        json_escape(&current),
        items.join(",")
    )
    .into_bytes()
}

struct Router<'a> {
    st: &'a State,
    p1: File,
    p2: File,
    pos: u64,
    enabled: bool,
    head: Vec<u8>,
    p1_start: u64,
    p1_end: u64,
    p2_start: u64,
    p2_end: u64,
    device_model: Option<String>,
    checked: bool,
    fail: Option<String>,
    wrote_p1: u64,
    wrote_p2: u64,
}

impl<'a> Router<'a> {
    fn enable(&mut self) -> io::Result<()> {
        let head = std::mem::take(&mut self.head);
        let (ip1, ip2) = parse_gpt(&head, boot_part() as usize - 1, root_part() as usize - 1)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let (lp1, lp2) = live_gpt()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        if ip1.start != lp1.start || ip1.size != lp1.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "p1 layout mismatch: image {}B@{} / device {}B@{}",
                    ip1.size, ip1.start, lp1.size, lp1.start
                ),
            ));
        }
        if ip2.start != lp2.start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("p2 start mismatch: image {} / device {}", ip2.start, lp2.start),
            ));
        }
        if ip2.size > lp2.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("package p2 ({}B) is larger than device p2 ({}B)", ip2.size, lp2.size),
            ));
        }
        self.p1_start = ip1.start;
        self.p1_end = ip1.start + ip1.size;
        self.p2_start = ip2.start;
        self.p2_end = ip2.start + ip2.size;
        self.st
            .apply_total
            .store(ip1.size + ip2.size, Ordering::Relaxed);
        print_console(&format!(
            "updater: image layout verified p1={}MiB p2={}MiB (device p2={}MiB)",
            ip1.size / 1048576,
            ip2.size / 1048576,
            lp2.size / 1048576
        ));
        self.enabled = true;
        self.pos = 0;
        self.route(&head)
    }

    // p1 暂存完成后、写 p2 之前校验升级包元数据。
    // 这一步失败时 eMMC 的 p2 还一个字节都没写。
    fn maybe_check(&mut self) -> io::Result<()> {
        if self.checked || !self.enabled || self.pos < self.p1_end {
            return Ok(());
        }
        self.checked = true;
        let _ = self.p1.sync_all();
        match validate_p1_stage(P1_STAGE, self.device_model.as_deref()) {
            Ok(meta) => {
                self.st.set_pkg(&format!(
                    "{} · {} · {}",
                    meta.model_id, meta.kernel, meta.build_id
                ));
                self.st.set_pkg_sup(&meta.supervisor);
                log_update(&format!(
                    "package ok: {} {} {} supervisor={}",
                    meta.model_id, meta.kernel, meta.build_id, meta.supervisor
                ));
                print_console(&format!(
                    "updater: package verified {} {} {} supervisor={}",
                    meta.model_id, meta.kernel, meta.build_id, meta.supervisor
                ));
                Ok(())
            }
            Err(e) => {
                self.fail = Some(e.clone());
                Err(io::Error::new(io::ErrorKind::InvalidData, e))
            }
        }
    }

    fn route(&mut self, buf: &[u8]) -> io::Result<()> {
        let mut i = 0usize;
        while i < buf.len() {
            self.maybe_check()?;
            let abs = self.pos;
            let mut dst = 0u8;
            let n;
            if abs >= self.p1_start && abs < self.p1_end {
                dst = 1;
                n = ((self.p1_end - abs) as usize).min(buf.len() - i);
            } else if abs >= self.p2_start && abs < self.p2_end {
                dst = 2;
                n = ((self.p2_end - abs) as usize).min(buf.len() - i);
            } else {
                let next = if abs < self.p1_start {
                    self.p1_start
                } else if abs < self.p2_start {
                    self.p2_start
                } else {
                    u64::MAX
                };
                n = (next.saturating_sub(abs) as usize).min(buf.len() - i);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::Other, "route stall"));
            }
            match dst {
                1 => {
                    self.p1.write_all(&buf[i..i + n])?;
                    self.wrote_p1 += n as u64;
                }
                2 => {
                    self.p2.write_all(&buf[i..i + n])?;
                    self.wrote_p2 += n as u64;
                }
                _ => {}
            }
            if dst != 0 {
                self.st
                    .applied
                    .store(self.wrote_p1 + self.wrote_p2, Ordering::Relaxed);
            }
            self.pos += n as u64;
            i += n;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), String> {
        if !self.enabled {
            self.enable().map_err(|e| e.to_string())?;
        }
        let need_p1 = self.p1_end - self.p1_start;
        let need_p2 = self.p2_end - self.p2_start;
        if self.wrote_p1 != need_p1 {
            return Err(format!("p1 write incomplete: {}/{} bytes", self.wrote_p1, need_p1));
        }
        if self.wrote_p2 != need_p2 {
            return Err(format!("p2 write incomplete: {}/{} bytes", self.wrote_p2, need_p2));
        }
        let _ = self.p1.sync_all();
        let _ = self.p2.sync_all();
        Ok(())
    }
}

impl Write for Router<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.enabled {
            self.head.extend_from_slice(buf);
            if self.head.len() >= HEAD_SIZE {
                self.enable()?;
            }
        } else {
            self.route(buf)?;
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn flash_image(st: &State, device: Option<&DeviceInfo>) -> Result<(), String> {
    let f = File::open(FW_PATH).map_err(|e| format!("open firmware: {e}"))?;
    let mut reader = BufReader::with_capacity(256 * 1024, f);
    let p1 = File::create(P1_STAGE).map_err(|e| format!("create {P1_STAGE}: {e}"))?;
    let p2 = OpenOptions::new()
        .write(true)
        .open(root_dev())
        .map_err(|e| format!("open {}: {e}", root_dev()))?;
    let mut router = Router {
        st,
        p1,
        p2,
        pos: 0,
        enabled: false,
        head: Vec::new(),
        p1_start: 0,
        p1_end: 0,
        p2_start: 0,
        p2_end: 0,
        device_model: device.map(|d| d.model_id.clone()),
        checked: false,
        fail: None,
        wrote_p1: 0,
        wrote_p2: 0,
    };
    match lzma_rs::xz_decompress(&mut reader, &mut router) {
        Ok(()) => {}
        Err(e) => {
            if let Some(msg) = router.fail.take() {
                return Err(msg);
            }
            return Err(format!("xz decompression failed: {e}"));
        }
    }
    router.finish()
}

// ---------- 文件操作 ----------

fn loop_mount(path: &str, mnt: &str) -> Result<String, String> {
    let ctl = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/loop-control")
        .map_err(|e| format!("open loop-control: {e}"))?;
    let idx = unsafe { libc::ioctl(ctl.as_raw_fd(), LOOP_CTL_GET_FREE) };
    if idx < 0 {
        return Err(format!("LOOP_CTL_GET_FREE: {}", io::Error::last_os_error()));
    }
    let dev = format!("/dev/loop{idx}");
    let lf = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dev)
        .map_err(|e| format!("open {dev}: {e}"))?;
    let f = File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    let r = unsafe { libc::ioctl(lf.as_raw_fd(), LOOP_SET_FD, f.as_raw_fd() as libc::c_ulong) };
    if r != 0 {
        return Err(format!("LOOP_SET_FD: {}", io::Error::last_os_error()));
    }
    if !mount(&dev, mnt, "ext4", libc::MS_RDONLY as libc::c_ulong, "") {
        unsafe { libc::ioctl(lf.as_raw_fd(), LOOP_CLR_FD, 0) };
        return Err(format!("mount {dev}: {}", io::Error::last_os_error()));
    }
    Ok(dev)
}

fn loop_umount(dev: &str, mnt: &str) {
    umount(mnt);
    if let Ok(lf) = OpenOptions::new().read(true).write(true).open(dev) {
        unsafe { libc::ioctl(lf.as_raw_fd(), LOOP_CLR_FD, 0) };
    }
}

fn copy_tree_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let name = e.file_name();
        if name.to_string_lossy() == "lost+found" {
            continue;
        }
        let s = e.path();
        let d = dst.join(&name);
        let md = fs::symlink_metadata(&s)?;
        let ft = md.file_type();
        if ft.is_dir() {
            copy_tree_atomic(&s, &d)?;
        } else if ft.is_symlink() {
            let target = fs::read_link(&s)?;
            let tmp = dst.join(format!(".{}.new", name.to_string_lossy()));
            let _ = fs::remove_file(&tmp);
            symlink(&target, &tmp)?;
            fs::rename(&tmp, &d)?;
        } else {
            let tmp = dst.join(format!(".{}.new", name.to_string_lossy()));
            let _ = fs::remove_file(&tmp);
            fs::copy(&s, &tmp)?;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(md.mode() & 0o7777));
            fs::rename(&tmp, &d)?;
        }
    }
    Ok(())
}

fn read_fdt_line(conf: &Path) -> Option<String> {
    let text = fs::read_to_string(conf).ok()?;
    text.lines().find_map(fdt_path_in_line)
}

fn rewrite_fdt(conf: &Path, fdt: &str) -> io::Result<()> {
    let text = fs::read_to_string(conf)?;
    let mut out = String::new();
    let mut done = false;
    for line in text.lines() {
        if let Some(new_line) = fdt_rewrite_line(line, fdt) {
            out.push_str(&new_line);
            out.push('\n');
            done = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        out.push_str(&format!("  FDT {fdt}\n"));
    }
    let tmp = conf.with_file_name("extlinux.conf.new");
    fs::write(&tmp, out)?;
    fs::rename(&tmp, conf)?;
    Ok(())
}

fn update_boot_files() -> Result<(), String> {
    let conf = Path::new(BOOT_DIR).join("extlinux/extlinux.conf");
    let old_fdt = read_fdt_line(&conf);
    // 旧包没有 variant 字段时按 full 处理
    let old_pkg_path = Path::new(BOOT_DIR).join("updater/package.json");
    let old_pkg = fs::read_to_string(&old_pkg_path).unwrap_or_default();
    let old_variant = {
        let v = json_get_str(&old_pkg, "variant").unwrap_or_default();
        if v.is_empty() { "full".to_string() } else { v }
    };

    // 保留上一版 supervisor，便于手动回退（不影响正在运行的实例）
    let live_initrd = Path::new(BOOT_DIR).join("updater/initrd.img");
    if live_initrd.is_file() {
        let prev = Path::new(BOOT_DIR).join("updater/initrd.img.prev");
        let _ = fs::remove_file(&prev);
        if let Err(e) = fs::copy(&live_initrd, &prev) {
            print_console(&format!("updater: failed to keep the old supervisor: {e}"));
        }
    }

    let dev = loop_mount(P1_STAGE, P1IMG)?;
    let res = (|| -> Result<(), String> {
        let src = Path::new(P1IMG);
        if !src.join("extlinux/extlinux.conf").is_file() {
            return Err("extlinux.conf is missing from the p1 image".into());
        }
        if !src.join("updater/initrd.img").is_file() {
            return Err("updater/initrd.img is missing from the p1 image".into());
        }
        copy_tree_atomic(src, Path::new(BOOT_DIR)).map_err(|e| format!("copy p1: {e}"))?;
        // supervisor 最后再原子替换一次：中途断电时旧 supervisor 仍然完好
        let src_initrd = src.join("updater/initrd.img");
        let dst_initrd = Path::new(BOOT_DIR).join("updater/initrd.img");
        let tmp = Path::new(BOOT_DIR).join("updater/.initrd.img.new");
        let _ = fs::remove_file(&tmp);
        fs::copy(&src_initrd, &tmp).map_err(|e| format!("copy updater initrd: {e}"))?;
        fs::rename(&tmp, &dst_initrd).map_err(|e| format!("rename updater initrd: {e}"))?;
        Ok(())
    })();
    loop_umount(&dev, P1IMG);
    let _ = fs::remove_file(P1_STAGE);
    res?;
    // 保留部署时切换过的 FDT（例如 -onekvm.dtb）：仅在包类型（variant）相同的情况下保留；
    // full ↔ onekvm 互刷时使用新包自带的默认 FDT（onekvm 包默认 OneKVM DTB）
    let new_pkg = fs::read_to_string(Path::new(BOOT_DIR).join("updater/package.json"))
        .unwrap_or_default();
    let new_variant = {
        let v = json_get_str(&new_pkg, "variant").unwrap_or_default();
        if v.is_empty() { "full".to_string() } else { v }
    };
    if old_variant == new_variant {
        if let Some(fdt) = old_fdt {
            let rel = fdt.trim_start_matches('/');
            if Path::new(BOOT_DIR).join(rel).exists() {
                rewrite_fdt(&conf, &fdt).map_err(|e| format!("failed to keep FDT: {e}"))?;
                print_console(&format!("updater: keeping FDT {fdt}"));
            }
        }
    } else {
        print_console(&format!(
            "updater: variant changed {} -> {}, using package default FDT",
            old_variant, new_variant
        ));
    }
    write_count(0);
    Ok(())
}

fn apply_image(st: &State) -> Result<(), String> {
    if !Path::new(FW_PATH).exists() {
        return Err("no firmware package".into());
    }
    // 只读旧 rootfs 取机型信息做校验；不备份、不回灌任何配置
    st.set_phase("preparing");
    let device = read_device_info();
    let _ = fs::write(UPDATE_LOG, "");
    log_update("update start");
    if let Some(d) = &device {
        st.set_device(&format!("{} · {} · {}", d.model_id, d.kernel, d.build_id));
        log_update(&format!("device: {} {} {}", d.model_id, d.kernel, d.build_id));
    }

    fs::create_dir_all("/boot/updater").map_err(|e| e.to_string())?;
    fs::write(INPROGRESS, "1").map_err(|e| format!("write marker: {e}"))?;
    sync_blocks();
    log_update("writing (update.inprogress set)");
    print_console("updater: writing (update.inprogress set)");

    st.set_phase("flashing");
    flash_image(st, device.as_ref())?;
    log_update("partitions written");
    print_console("updater: partitions written");

    st.set_phase("bootfiles");
    update_boot_files()?;
    log_update("boot files updated");
    print_console("updater: boot files updated");

    let _ = fs::remove_file(INPROGRESS);
    write_count(0);
    let _ = fs::remove_file(P1_STAGE);
    let _ = fs::remove_file(FW_PATH);
    log_update("done");
    sync_blocks();
    st.set_phase("done");
    print_console("updater: update complete, rebooting");
    Ok(())
}

fn sync_blocks() {
    unsafe {
        libc::sync();
    }
}

// ---------- HTTP ----------

struct State {
    uploaded: AtomicU64,
    total: AtomicU64,
    applied: AtomicU64,
    apply_total: AtomicU64,
    busy: AtomicBool,
    phase: Mutex<String>,
    sha: Mutex<String>,
    device: Mutex<String>,
    pkg: Mutex<String>,
    sup: Mutex<String>,
    pkg_sup: Mutex<String>,
}

impl State {
    fn new() -> Self {
        Self {
            uploaded: AtomicU64::new(0),
            total: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            apply_total: AtomicU64::new(0),
            busy: AtomicBool::new(false),
            phase: Mutex::new("idle".into()),
            sha: Mutex::new(String::new()),
            device: Mutex::new(String::new()),
            pkg: Mutex::new(String::new()),
            sup: Mutex::new(String::from(SUPERVISOR_VERSION)),
            pkg_sup: Mutex::new(String::new()),
        }
    }
    fn set_phase(&self, p: &str) {
        *self.phase.lock().unwrap() = p.to_string();
    }
    fn set_device(&self, s: &str) {
        *self.device.lock().unwrap() = s.to_string();
    }
    fn set_pkg(&self, s: &str) {
        *self.pkg.lock().unwrap() = s.to_string();
    }
    fn set_pkg_sup(&self, s: &str) {
        *self.pkg_sup.lock().unwrap() = s.to_string();
    }
}

fn http_response(mut stream: &TcpStream, code: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {code}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store, no-cache, must-revalidate\r\nPragma: no-cache\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn progress_json(st: &State) -> Vec<u8> {
    let phase = st.phase.lock().unwrap().clone();
    let sha = st.sha.lock().unwrap().clone();
    let device = st.device.lock().unwrap().clone();
    let pkg = st.pkg.lock().unwrap().clone();
    let sup = st.sup.lock().unwrap().clone();
    let pkg_sup = st.pkg_sup.lock().unwrap().clone();
    format!(
        "{{\"uploaded\":{},\"total\":{},\"applied\":{},\"apply_total\":{},\"phase\":\"{}\",\"sha\":\"{}\",\"device\":\"{}\",\"pkg\":\"{}\",\"sup\":\"{}\",\"pkg_sup\":\"{}\"}}",
        st.uploaded.load(Ordering::Relaxed),
        st.total.load(Ordering::Relaxed),
        st.applied.load(Ordering::Relaxed),
        st.apply_total.load(Ordering::Relaxed),
        json_escape(&phase),
        json_escape(&sha),
        json_escape(&device),
        json_escape(&pkg),
        json_escape(&sup),
        json_escape(&pkg_sup)
    )
    .into_bytes()
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn read_request_head(stream: &mut TcpStream) -> std::io::Result<(String, String, usize, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let head_end;
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            head_end = pos + 4;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "header too large"));
        }
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut content_len = 0usize;
    for line in lines {
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_len = v.trim().parse().unwrap_or(0);
            break;
        }
    }
    let body_prefix = buf[head_end..].to_vec();
    Ok((method, path, content_len, body_prefix))
}

fn handle_conn(mut stream: TcpStream, st: Arc<State>, listener_ip: String) {
    let (method, path, content_len, body_prefix) = match read_request_head(&mut stream) {
        Ok(v) => v,
        Err(_) => return,
    };
    let path_base = path.split('?').next().unwrap_or("/");
    let query = path.splitn(2, '?').nth(1).unwrap_or("");
    match (method.as_str(), path_base) {
        ("GET", "/") => {
            http_response(&stream, "200 OK", "text/html; charset=utf-8", UI_HTML.as_bytes());
        }
        ("GET", "/state") | ("GET", "/progress") => {
            let body = progress_json(&st);
            http_response(&stream, "200 OK", "application/json", &body);
        }
        ("GET", "/dtb") => {
            let body = dtb_json();
            http_response(&stream, "200 OK", "application/json", &body);
        }
        ("POST", "/dtb") => {
            if st.busy.load(Ordering::SeqCst) {
                http_response(&stream, "409 Conflict", "text/plain", b"busy");
                return;
            }
            let name = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("name="))
                .unwrap_or("");
            let manifest = read_dtb_manifest();
            if !manifest.method.is_empty() && !manifest.method.eq_ignore_ascii_case("extlinux") {
                http_response(
                    &stream,
                    "400 Bad Request",
                    "text/plain",
                    b"unsupported DTB method",
                );
                return;
            }
            let Some(v) = manifest.variants.iter().find(|v| v.name == name) else {
                http_response(
                    &stream,
                    "400 Bad Request",
                    "text/plain",
                    b"unknown dtb variant",
                );
                return;
            };
            match switch_fdt(&v.path) {
                Ok(()) => {
                    let body = format!(
                        "{{\"ok\":true,\"current\":\"{}\"}}",
                        json_escape(&v.path)
                    );
                    http_response(&stream, "200 OK", "application/json", body.as_bytes());
                }
                Err(e) => {
                    http_response(
                        &stream,
                        "500 Internal Server Error",
                        "text/plain",
                        e.as_bytes(),
                    );
                }
            }
        }
        ("POST", "/reboot") => {
            if st.busy.load(Ordering::SeqCst) {
                http_response(&stream, "409 Conflict", "text/plain", b"busy");
                return;
            }
            http_response(&stream, "200 OK", "text/plain", b"rebooting");
            thread::spawn(|| {
                thread::sleep(Duration::from_secs(2));
                print_console("updater: rebooting (user)");
                unsafe { libc::reboot(libc::RB_AUTOBOOT) };
            });
        }
        ("POST", "/upload") => {
            if st.busy.load(Ordering::SeqCst) {
                http_response(&stream, "409 Conflict", "text/plain", b"busy");
                return;
            }
            if content_len as u64 > MAX_UPLOAD {
                http_response(&stream, "413 Payload Too Large", "text/plain", b"package too large");
                return;
            }
            st.total.store(content_len as u64, Ordering::Relaxed);
            st.uploaded.store(0, Ordering::Relaxed);
            st.applied.store(0, Ordering::Relaxed);
            st.apply_total.store(0, Ordering::Relaxed);
            *st.sha.lock().unwrap() = String::new();
            st.set_phase("uploading");
            let mut f = match File::create(FW_PATH) {
                Ok(f) => f,
                Err(e) => {
                    http_response(&stream, "500 Internal Server Error", "text/plain",
                        format!("create: {e}").as_bytes());
                    return;
                }
            };
            let mut hasher = Sha256::new();
            let mut got: u64 = 0;
            let prefix = &body_prefix[..body_prefix.len().min(content_len)];
            if f.write_all(prefix).is_err() {
                st.set_phase("error: upload");
                return;
            }
            hasher.update(prefix);
            got += prefix.len() as u64;
            st.uploaded.store(got, Ordering::Relaxed);
            let mut tmp = [0u8; 1024 * 1024];
            while got < content_len as u64 {
                let want = ((content_len as u64 - got) as usize).min(tmp.len());
                match stream.read(&mut tmp[..want]) {
                    Ok(0) => break,
                    Ok(n) => {
                        if f.write_all(&tmp[..n]).is_err() {
                            st.set_phase("error: upload");
                            return;
                        }
                        hasher.update(&tmp[..n]);
                        got += n as u64;
                        st.uploaded.store(got, Ordering::Relaxed);
                    }
                    Err(_) => {
                        st.set_phase("error: upload");
                        return;
                    }
                }
            }
            let _ = f.flush();
            let _ = f.sync_all();
            let digest = hasher.finalize();
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            *st.sha.lock().unwrap() = hex.clone();
            st.set_phase("uploaded");
            let body = format!("{{\"sha256\":\"{hex}\",\"size\":{got}}}");
            http_response(&stream, "200 OK", "application/json", body.as_bytes());
        }
        ("POST", "/flash") => {
            let sha = st.sha.lock().unwrap().clone();
            if sha.is_empty() {
                http_response(&stream, "409 Conflict", "text/plain", b"no package uploaded");
                return;
            }
            if st.busy.swap(true, Ordering::SeqCst) {
                http_response(&stream, "409 Conflict", "text/plain", b"busy");
                return;
            }
            match apply_image(&st) {
                Ok(()) => {
                    let body = progress_json(&st);
                    http_response(&stream, "200 OK", "application/json", &body);
                    thread::spawn(|| {
                        thread::sleep(Duration::from_secs(4));
                        print_console("updater: rebooting");
                        unsafe { libc::reboot(libc::RB_AUTOBOOT) };
                    });
                }
                Err(e) => {
                    log_update(&format!("error: {e}"));
                    st.busy.store(false, Ordering::SeqCst);
                    st.set_phase(&format!("error: {e}"));
                    print_console(&format!("updater: update failed: {e}"));
                    http_response(&stream, "500 Internal Server Error", "text/plain", e.as_bytes());
                }
            }
        }
        ("POST", "/boot") => {
            if st.busy.load(Ordering::SeqCst) {
                http_response(&stream, "409 Conflict", "text/plain", b"busy");
                return;
            }
            let _ = fs::remove_file(INPROGRESS);
            http_response(&stream, "200 OK", "text/plain", b"booting system");
            let _ = listener_ip;
            if let Err(e) = boot_system() {
                print_console(&format!("updater: boot failed: {e}"));
            }
        }
        _ => {
            http_response(&stream, "404 Not Found", "text/plain", b"not found");
        }
    }
}

fn run_updater(port: u16, device: Option<DeviceInfo>) -> ! {
    let ip = iface_ip().unwrap_or_else(|| "0.0.0.0".into());
    print_console(&format!("okvm-updater: update mode, http://{ip}:{port}/"));
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let listener = TcpListener::bind(addr).expect("bind web port");
    let st = Arc::new(State::new());
    if let Some(d) = device {
        st.set_device(&format!("{} · {} · {}", d.model_id, d.kernel, d.build_id));
    }
    st.set_phase("waiting");
    for conn in listener.incoming() {
        if let Ok(stream) = conn {
            let st = st.clone();
            let ip = ip.clone();
            thread::spawn(move || handle_conn(stream, st, ip));
        }
    }
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

// Shimeta AIoT-3588A 的 MCU 看门狗（i2c-6 @0x62，60 秒超时）。
// 正常系统由 rk3588-mcu-keepalive 喂；SURE 更新模式里没人喂，60 秒后 MCU 硬复位，
// 更新页刚打开就断。这里由 supervisor 自己喂（协议与 rk3588-mcu-keepalive 一致）。
fn start_mcu_keepalive() {
    const I2C_SLAVE: libc::c_ulong = 0x0703;
    thread::spawn(|| loop {
        let fd = unsafe {
            libc::open(
                b"/dev/i2c-6\0".as_ptr() as *const libc::c_char,
                libc::O_RDWR,
            )
        };
        if fd < 0 {
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        unsafe {
            libc::ioctl(fd, I2C_SLAVE, 0x62 as libc::c_int);
            libc::write(fd, b"\x32\x01".as_ptr() as *const libc::c_void, 2);
        }
        thread::sleep(Duration::from_millis(10));
        unsafe {
            libc::write(fd, b"\x51\x33".as_ptr() as *const libc::c_void, 2);
        }
        thread::sleep(Duration::from_secs(1));
        loop {
            unsafe {
                libc::write(fd, b"\x33\xAB".as_ptr() as *const libc::c_void, 2);
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
}

fn main() {
    println!("okvm-updater: starting as init");
    // 测试模式：在运行中的系统里当普通进程跑 Web 部分，不挂载、不 chroot
    if let Ok(p) = std::env::var("OKVM_UPDATER_TEST") {
        let port: u16 = p.parse().unwrap_or(8081);
        run_updater(port, None);
    }
    for (src, dst, fstype, data) in [
        ("devtmpfs", "/dev", "devtmpfs", ""),
        ("proc", "/proc", "proc", ""),
        ("sysfs", "/sys", "sysfs", ""),
    ] {
        mount(src, dst, fstype, 0, data);
    }
    start_mcu_keepalive();
    let _ = fs::create_dir_all("/tmp");
    mount("tmpfs", "/tmp", "tmpfs", 0, "size=1800M");
    let _ = fs::create_dir_all(BOOT_DIR);
    let _ = fs::create_dir_all(NEWROOT);
    let _ = fs::create_dir_all(P1IMG);

    // 等 SD/eMMC 枚举完（dwmmc 探测可能晚于 /init，Rock 3C 实测约 60ms）
    match wait_for_disk(8000) {
        Some(d) => print_console(&format!("okvm-updater: disk ready at {d}")),
        None => print_console("okvm-updater: no disk found within 8s"),
    }

    let mut want_update = false;
    if mount(&boot_dev(), BOOT_DIR, "ext4", 0, "") {
        let count = read_count();
        let next = count.saturating_add(1);
        write_count(next);
        if Path::new(INPROGRESS).exists() {
            print_console(&format!(
                "okvm-updater: update in progress, staying in update mode (bootcount {next})"
            ));
            want_update = true;
        } else if Path::new(REQUEST).exists() {
            let _ = fs::remove_file(REQUEST);
            print_console(&format!("okvm-updater: update requested (bootcount {next})"));
            want_update = true;
        } else if next > MAX_BOOT_ATTEMPTS {
            print_console(&format!(
                "okvm-updater: bootcount {next} > {MAX_BOOT_ATTEMPTS}, entering update mode"
            ));
            want_update = true;
        }
    } else {
        print_console("okvm-updater: cannot mount boot partition, entering update mode");
        want_update = true;
    }

    let web_port = configured_web_port();
    if want_update {
        let device = read_device_info();
        match setup_network() {
            Some(ip) => print_console(&format!("okvm-updater: network up at {ip}")),
            None => print_console("okvm-updater: network setup failed"),
        }
        run_updater(web_port, device);
    }

    match boot_system() {
        Ok(()) => unreachable!(),
        Err(e) => {
            print_console(&format!("okvm-updater: boot system failed: {e}"));
            let _ = setup_network();
            run_updater(web_port, read_device_info());
        }
    }
}
