//! Where addresses that other devices state may lead.

use std::net::IpAddr;

/// Whether an IP address may be another device's: not this computer's own, nor one that means
/// something on its link alone, as those of a network without DHCP and of a cloud's own
/// services do, nor a group's, nor none. Those of private networks are, as a home's are, and a
/// VPN's.
#[must_use]
pub fn is_of_another_device(ip: IpAddr) -> bool {
	match ip.to_canonical() {
		IpAddr::V4(ip) => {
			let first = ip.octets()[0];
			// 240.0.0.0/4 is reserved, and holds the broadcast address.
			!(first == 0
				|| first >= 240
				|| ip.is_loopback()
				|| ip.is_link_local()
				|| ip.is_multicast())
		}
		IpAddr::V6(ip) => {
			!(ip.is_unspecified()
				|| ip.is_loopback()
				|| ip.is_unicast_link_local()
				|| ip.is_multicast())
		}
	}
}

/// Whether an IP address is one of the Internet, for which a public authority may sign a
/// certificate: not of a private network either, nor of a carrier's own.
pub(crate) fn is_public(ip: IpAddr) -> bool {
	is_of_another_device(ip)
		&& match ip.to_canonical() {
			IpAddr::V4(ip) => {
				let [first, second, ..] = ip.octets();
				let of_a_carrier = first == 100 && (64..128).contains(&second);
				!(ip.is_private() || of_a_carrier)
			}
			IpAddr::V6(ip) => !ip.is_unique_local(),
		}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_address_of_another_device_is_none_of_this_computer_or_its_link() {
		let of = |ip: &str| {
			let ip = ip.parse().expect("an address");
			(is_of_another_device(ip), is_public(ip))
		};
		for ip in [
			"127.0.0.1",
			"127.8.9.1",
			"0.0.0.0",
			"0.1.2.3",
			"169.254.169.254",
			"224.0.0.251",
			"255.255.255.255",
			"240.0.0.1",
			"::",
			"::1",
			"fe80::1",
			"ff02::fb",
			"::ffff:127.0.0.1",
			"::ffff:169.254.1.1",
		] {
			assert_eq!(of(ip), (false, false), "{ip}");
		}
		for ip in [
			"192.168.1.10",
			"10.0.0.1",
			"172.16.0.1",
			"100.64.0.1",
			"fd12:3456::1",
			"::ffff:10.0.0.1",
		] {
			assert_eq!(of(ip), (true, false), "{ip}");
		}
		for ip in ["203.0.113.7", "100.128.0.1", "2001:db8::7"] {
			assert_eq!(of(ip), (true, true), "{ip}");
		}
	}
}
