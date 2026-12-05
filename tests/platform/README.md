# Platform SSDT fixture

`thermal_battery.asl` is a minimal ACPI SSDT with a ThermalZone (`TZ01`,
literal `_TMP` = 33.0 C, `_PSV` = 70.0 C) and a battery (`BAT0`, literal
`_BIF` with 52000 mWh design / 48000 mWh last-full / 11000 mV).

`thermal_battery.aml` is the compiled table (163 bytes, checksum 0), built
with:

    iasl -p thermal_battery thermal_battery.asl

It is injected by the platform harness with QEMU's `-acpitable
file=...`, so the machine's firmware really publishes it and the kernel's
ACPI walker must find it.  No host `iasl` is needed at test time; the AML is
a checked-in fixture.  Regenerate it only when the `.asl` changes.
