/*
 * ThinkpadFnCtrl - shared kernel/user interface
 *
 * Used by:
 *   driver/driver.c            (kernel mode)
 *   app/src/lib.rs             (user mode, constants mirrored and unit-tested)
 *
 * Keep the numeric IOCTL values and FNC_STATUS layout in sync with app/src/lib.rs.
 */
#ifndef THINKPAD_FNCTRL_IOCTL_H
#define THINKPAD_FNCTRL_IOCTL_H

/* Driver / device names. */
#define FNC_SERVICE_NAME      "ThinkpadFnCtrl"
#define FNC_DEVICE_NT_NAME    "\\Device\\ThinkpadFnCtrl"
#define FNC_DEVICE_SYMLINK    "\\DosDevices\\ThinkpadFnCtrl"
#define FNC_DEVICE_WIN32_NAME "\\\\.\\ThinkpadFnCtrl"

/* Registry location for the persisted desired state. */
#define FNC_REG_PARAMETERS    "\\Registry\\Machine\\System\\CurrentControlSet\\Services\\ThinkpadFnCtrl\\Parameters"
#define FNC_REG_VALUE_SWAP    "SwapEnabled"

/*
 * Control codes.
 *
 * FILE_DEVICE_UNKNOWN = 0x22, METHOD_BUFFERED = 0, FILE_ANY_ACCESS = 0
 *   CTL_CODE(0x22, 0x800, 0, 0) = 0x00222000
 *   CTL_CODE(0x22, 0x801, 0, 0) = 0x00222004
 *   CTL_CODE(0x22, 0x802, 0, 0) = 0x00222008
 */
#define IOCTL_FNC_GET_STATUS  CTL_CODE(FILE_DEVICE_UNKNOWN, 0x800, METHOD_BUFFERED, FILE_ANY_ACCESS)
#define IOCTL_FNC_SET_SWAP    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x801, METHOD_BUFFERED, FILE_ANY_ACCESS)
#define IOCTL_FNC_REAPPLY     CTL_CODE(FILE_DEVICE_UNKNOWN, 0x802, METHOD_BUFFERED, FILE_ANY_ACCESS)

#define FNC_STATUS_VERSION    1u
#define FNC_STATE_UNKNOWN     0xFFFFFFFFu

/*
 * Status block returned by IOCTL_FNC_GET_STATUS / SET_SWAP / REAPPLY.
 * All members are 32-bit so the layout is identical on x86 and x64.
 */
typedef struct _FNC_STATUS {
    unsigned int Size;            /* sizeof(FNC_STATUS) == 32 */
    unsigned int Version;         /* FNC_STATUS_VERSION */
    unsigned int SwapEnabled;     /* persisted desired state: 0 = off, 1 = swapped */
    unsigned int KeyboardPresent; /* 1 if a matching HID interface is currently enumerated */
    unsigned int AppliedOk;       /* 1 if the last apply attempt sent the report successfully */
    unsigned int AppliedState;    /* state last applied, or FNC_STATE_UNKNOWN */
    unsigned int LastStatus;      /* NTSTATUS (as raw bits) of the last apply attempt */
    unsigned int Flags;           /* reserved, 0 */
} FNC_STATUS;
typedef FNC_STATUS *PFNC_STATUS;

/*
 * ThinkPad X12 Detachable Gen 1 (20UV) keyboard, USB\VID_17EF&PID_60FE.
 *
 * The Fn/Ctrl swap is a vendor HID output report:
 *   report ID 0x09, payload 0xB4, value 0x01 (normal) or 0x02 (swapped).
 * On the wire this becomes USB class-interface SET_REPORT:
 *   bmRequestType=0x21 bRequest=0x09 wValue=0x0209 wIndex=1 wLength=3
 *   data = 09 B4 01 / 09 B4 02
 * Source: manueljaeckle/thinkpad_x12_fn_switcher,
 *         eliezerlp/thinkpad-x12-fn-switcher-windows,
 *         alexpdp7/lenovo-thinkpad-x12-detachable-gen1-swap-ctrl-fn-linux (usb.pdml).
 */
#define FNC_X12_VENDOR_ID       0x17EFu
#define FNC_X12_PRODUCT_ID      0x60FEu
#define FNC_X12_REPORT_ID       0x09u
#define FNC_X12_CMD_SWAP        0xB4u
#define FNC_X12_VALUE_NORMAL    0x01u
#define FNC_X12_VALUE_SWAPPED   0x02u

#endif /* THINKPAD_FNCTRL_IOCTL_H */
