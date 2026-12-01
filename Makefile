# krunmon needs the hypervisor entitlement to run VMs. Development builds are
# signed ad hoc.
all:
	cargo build --release
	codesign --force --sign - --entitlements krunmon.entitlements target/release/krunmon

test:
	cargo test

clean:
	cargo clean

.PHONY: all test clean
