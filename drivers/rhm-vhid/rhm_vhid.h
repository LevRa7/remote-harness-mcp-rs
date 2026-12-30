#pragma once

#include <windows.h>
#include <wdf.h>
#include <vhf.h>

#define RHM_VHID_DEVICE_NAME     L"\\Device\\RhmVhid"
#define RHM_VHID_SYMBOLIC_LINK   L"\\DosDevices\\RhmVhid"

// CTL_CODE(FILE_DEVICE_UNKNOWN=0x22, 0x801, METHOD_BUFFERED=0, FILE_WRITE_DATA=2)
// Matches IOCTL_RHM_VHID_SUBMIT_REPORT in crates/rhm-input-broker/src/main.rs.
#define IOCTL_RHM_VHID_SUBMIT_REPORT \
    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x801, METHOD_BUFFERED, FILE_WRITE_DATA)

#define RHM_VHID_REPORT_ID_MOUSE    1
#define RHM_VHID_REPORT_ID_KEYBOARD 2

#pragma pack(push, 1)
typedef struct _RHM_VHID_MOUSE_REPORT {
    UCHAR  ReportId;   // 1
    UCHAR  Buttons;    // bit 0: Left, bit 1: Right, bit 2: Middle
    USHORT X;          // 0..32767 absolute virtual desktop X
    USHORT Y;          // 0..32767 absolute virtual desktop Y
    CHAR   WheelV;     // -127..127 vertical wheel
    CHAR   WheelH;     // -127..127 horizontal AC Pan
} RHM_VHID_MOUSE_REPORT, *PRHM_VHID_MOUSE_REPORT;

typedef struct _RHM_VHID_KEYBOARD_REPORT {
    UCHAR ReportId;    // 2
    UCHAR Modifiers;   // bitmask for 0xE0..0xE7
    UCHAR Reserved;    // 0
    UCHAR Keys[6];     // USB HID Usage Page 0x07 codes
} RHM_VHID_KEYBOARD_REPORT, *PRHM_VHID_KEYBOARD_REPORT;
#pragma pack(pop)

C_ASSERT(sizeof(RHM_VHID_MOUSE_REPORT) == 8);
C_ASSERT(sizeof(RHM_VHID_KEYBOARD_REPORT) == 9);

typedef struct _RHM_VHID_DEVICE_CONTEXT {
    VHFHANDLE VhfHandle;
} RHM_VHID_DEVICE_CONTEXT, *PRHM_VHID_DEVICE_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(RHM_VHID_DEVICE_CONTEXT, RhmVhidGetDeviceContext)

// Composite HID Report Descriptor:
// - Report ID 1: Absolute Mouse (Buttons 1-3, X/Y 0..32767, Wheel, AC Pan)
// - Report ID 2: Standard 6KRO Boot Keyboard (Modifiers + 6 keys)
static const UCHAR g_RhmVhidReportDescriptor[] = {
    // --- Collection 1: Absolute Mouse (Report ID 1) ---
    0x05, 0x01,        // Usage Page (Generic Desktop)
    0x09, 0x02,        // Usage (Mouse)
    0xA1, 0x01,        // Collection (Application)
    0x85, 0x01,        //   Report ID (1)
    0x09, 0x01,        //   Usage (Pointer)
    0xA1, 0x00,        //   Collection (Physical)
    0x05, 0x09,        //     Usage Page (Button)
    0x19, 0x01,        //     Usage Minimum (Button 1)
    0x29, 0x03,        //     Usage Maximum (Button 3)
    0x15, 0x00,        //     Logical Minimum (0)
    0x25, 0x01,        //     Logical Maximum (1)
    0x95, 0x03,        //     Report Count (3)
    0x75, 0x01,        //     Report Size (1)
    0x81, 0x02,        //     Input (Data, Variable, Absolute)
    0x95, 0x01,        //     Report Count (1)
    0x75, 0x05,        //     Report Size (5)
    0x81, 0x03,        //     Input (Constant) - padding
    0x05, 0x01,        //     Usage Page (Generic Desktop)
    0x09, 0x30,        //     Usage (X)
    0x09, 0x31,        //     Usage (Y)
    0x15, 0x00,        //     Logical Minimum (0)
    0x26, 0xFF, 0x7F,  //     Logical Maximum (32767)
    0x75, 0x10,        //     Report Size (16)
    0x95, 0x02,        //     Report Count (2)
    0x81, 0x02,        //     Input (Data, Variable, Absolute)
    0x09, 0x38,        //     Usage (Wheel)
    0x15, 0x81,        //     Logical Minimum (-127)
    0x25, 0x7F,        //     Logical Maximum (127)
    0x75, 0x08,        //     Report Size (8)
    0x95, 0x01,        //     Report Count (1)
    0x81, 0x06,        //     Input (Data, Variable, Relative)
    0x05, 0x0C,        //     Usage Page (Consumer)
    0x0A, 0x38, 0x02,  //     Usage (AC Pan)
    0x15, 0x81,        //     Logical Minimum (-127)
    0x25, 0x7F,        //     Logical Maximum (127)
    0x75, 0x08,        //     Report Size (8)
    0x95, 0x01,        //     Report Count (1)
    0x81, 0x06,        //     Input (Data, Variable, Relative)
    0xC0,              //   End Collection (Physical)
    0xC0,              // End Collection (Application)

    // --- Collection 2: Keyboard (Report ID 2) ---
    0x05, 0x01,        // Usage Page (Generic Desktop)
    0x09, 0x06,        // Usage (Keyboard)
    0xA1, 0x01,        // Collection (Application)
    0x85, 0x02,        //   Report ID (2)
    0x05, 0x07,        //   Usage Page (Keyboard/Keypad)
    0x19, 0xE0,        //   Usage Minimum (Left Control)
    0x29, 0xE7,        //   Usage Maximum (Right GUI)
    0x15, 0x00,        //   Logical Minimum (0)
    0x25, 0x01,        //   Logical Maximum (1)
    0x75, 0x01,        //   Report Size (1)
    0x95, 0x08,        //   Report Count (8)
    0x81, 0x02,        //   Input (Data, Variable, Absolute) - Modifiers
    0x95, 0x01,        //   Report Count (1)
    0x75, 0x08,        //   Report Size (8)
    0x81, 0x01,        //   Input (Constant) - Reserved byte
    0x95, 0x06,        //   Report Count (6)
    0x75, 0x08,        //   Report Size (8)
    0x15, 0x00,        //   Logical Minimum (0)
    0x25, 0xE7,        //   Logical Maximum (231)
    0x05, 0x07,        //   Usage Page (Keyboard/Keypad)
    0x19, 0x00,        //   Usage Minimum (0)
    0x29, 0xE7,        //   Usage Maximum (231)
    0x81, 0x00,        //   Input (Data, Array) - Key array
    0xC0               // End Collection (Application)
};
