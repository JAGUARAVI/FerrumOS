DefinitionBlock ("", "SSDT", 2, "FERRUM", "PLATTEST", 0x00000001)
{
    Scope (\_SB)
    {
        ThermalZone (TZ01)
        {
            Name (_HID, EisaId ("PNP0A06"))
            Name (_TMP, 3302)
            Name (_PSV, 3432)
        }
        Device (BAT0)
        {
            Name (_HID, EisaId ("PNP0C0A"))
            Name (_UID, 1)
            Name (_PCL, Package (1) { \_SB })
            Name (_BIF, Package (13) {
                0, 52000, 48000, 1, 11000,
                3000, 1500, 100, 100, "LION", "FER", "0", "0001"
            })
            Name (_BST, Package (4) {
                0,        // state: idle/full
                0,        // present rate (unknown)
                48000,    // remaining capacity (mWh)
                11000     // present voltage (mV)
            })
        }
    }
}
