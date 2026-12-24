/*
 * ThinkpadFnCtrl.sys
 *
 * Kernel-mode helper driver for swapping the Fn and Ctrl keys on the
 * ThinkPad X12 Detachable Gen 1 (20UV) detachable keyboard (USB\VID_17EF&PID_60FE).
 *
 * Why not a keyboard filter driver?
 *   The Fn key is consumed by the detachable keyboard's own firmware and never
 *   reaches the Windows keyboard stack as a scancode. Lenovo's official swap
 *   (Vantage / Keyboard Manager) is a vendor HID output report sent to the
 *   keyboard: report ID 0x09, payload 0xB4, value 0x01 (normal) / 0x02 (swap).
 *   This driver sends that report from kernel mode, remembers the desired
 *   state, and re-applies it whenever the keyboard is attached or the system
 *   resumes/reboots.
 *
 * The driver is a non-PnP (legacy) kernel service: no INF or CAT file is needed,
 * only the signature on ThinkpadFnCtrl.sys.
 *
 * User-mode contract: shared/thinkpad_fnctrl_ioctl.h
 */

#include <ntddk.h>
#include <hidclass.h>
#include <hidusage.h>
#include <hidpi.h>
#include <wdmsec.h>

#include "../shared/thinkpad_fnctrl_ioctl.h"

#define FNC_POOL_TAG 'cFnT'

#define FNC_DEVICE_NAME_W      L"\\Device\\ThinkpadFnCtrl"
#define FNC_SYMLINK_NAME_W     L"\\DosDevices\\ThinkpadFnCtrl"
#define FNC_REG_PARAMETERS_W   L"\\Registry\\Machine\\System\\CurrentControlSet\\Services\\ThinkpadFnCtrl\\Parameters"
#define FNC_REG_VALUE_SWAP_W   L"SwapEnabled"

#define FNC_MAX_PREPARSED_SIZE 0x10000u
#define FNC_MAX_REPORT_SIZE    4096u
#define FNC_WORKER_RETRIES     8u
#define FNC_WORKER_RETRY_MS    200u

/* Device interface class and PnP event GUIDs (values from wdmguid.h / hidclass.h). */
static const GUID g_HidInterfaceClassGuid = {
    0x4d1e55b2, 0xf16f, 0x11cf, { 0x88, 0xcb, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30 }
};
static const GUID g_DeviceInterfaceArrivalGuid = {
    0xcb3a4004, 0x46f0, 0x11d0, { 0xb0, 0x8f, 0x00, 0x60, 0x97, 0x13, 0x05, 0x3f }
};
static const GUID g_DeviceInterfaceRemovalGuid = {
    0xcb3a4005, 0x46f0, 0x11d0, { 0xb0, 0x8f, 0x00, 0x60, 0x97, 0x13, 0x05, 0x3f }
};

/* Driver state. All fields below g_Lock are protected by g_Lock. */
static KMUTEX g_Lock;
static ULONG g_SwapEnabled;
static ULONG g_KeyboardPresent;
static ULONG g_AppliedOk;
static ULONG g_AppliedState = FNC_STATE_UNKNOWN;
static NTSTATUS g_LastStatus = STATUS_DEVICE_NOT_CONNECTED;
static PDEVICE_OBJECT g_DeviceObject;
static PVOID g_NotificationEntry;
static KEVENT g_WorkEvent;
static PETHREAD g_WorkerThread;
static volatile LONG g_StopWorker;

/* ------------------------------------------------------------------------- */
/* Small string helpers (no CRT dependency)                                  */
/* ------------------------------------------------------------------------- */

static SIZE_T FncWcsLen(PCWSTR s)
{
    SIZE_T n = 0;
    while (s[n] != L'\0') {
        n++;
    }
    return n;
}

static WCHAR FncToLower(WCHAR c)
{
    if (c >= L'A' && c <= L'Z') {
        return (WCHAR)(c - L'A' + L'a');
    }
    return c;
}

static BOOLEAN FncContainsNoCaseN(PCWSTR haystack, SIZE_T hayLen, PCWSTR needle)
{
    SIZE_T needleLen = FncWcsLen(needle);
    SIZE_T i;

    if (needleLen == 0) {
        return TRUE;
    }
    if (hayLen < needleLen) {
        return FALSE;
    }
    for (i = 0; i + needleLen <= hayLen; i++) {
        SIZE_T j = 0;
        while (j < needleLen && FncToLower(haystack[i + j]) == FncToLower(needle[j])) {
            j++;
        }
        if (j == needleLen) {
            return TRUE;
        }
    }
    return FALSE;
}

static BOOLEAN FncContainsNoCase(PCWSTR haystack, PCWSTR needle)
{
    return FncContainsNoCaseN(haystack, FncWcsLen(haystack), needle);
}

static BOOLEAN FncIsTargetNameN(PCWSTR name, SIZE_T nameLen)
{
    return (BOOLEAN)(FncContainsNoCaseN(name, nameLen, L"vid_17ef") &&
                     FncContainsNoCaseN(name, nameLen, L"pid_60fe"));
}

static BOOLEAN FncIsTargetName(PCWSTR name)
{
    return FncIsTargetNameN(name, FncWcsLen(name));
}

/*
 * Candidate priority mirrors the known-good Windows user-mode implementation:
 *   0: MI_01&Col06 (vendor collection that accepts report ID 0x09)
 *   1: other MI_01 collections
 *   2: anything else matching VID/PID
 */
static ULONG FncPathPriority(PCWSTR path)
{
    if (FncContainsNoCase(path, L"col06") && FncContainsNoCase(path, L"mi_01")) {
        return 0;
    }
    if (FncContainsNoCase(path, L"mi_01")) {
        return 1;
    }
    return 2;
}

/* ------------------------------------------------------------------------- */
/* Registry persistence                                                      */
/* ------------------------------------------------------------------------- */

static NTSTATUS FncOpenParametersKey(ACCESS_MASK access, PHANDLE keyOut)
{
    UNICODE_STRING keyPath;
    OBJECT_ATTRIBUTES oa;

    RtlInitUnicodeString(&keyPath, FNC_REG_PARAMETERS_W);
    InitializeObjectAttributes(&oa, &keyPath, OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE, NULL, NULL);
    return ZwOpenKey(keyOut, access, &oa);
}

static ULONG FncLoadSwapSetting(VOID)
{
    HANDLE key = NULL;
    ULONG value = 0;

    if (NT_SUCCESS(FncOpenParametersKey(KEY_QUERY_VALUE, &key))) {
        UCHAR buffer[sizeof(KEY_VALUE_PARTIAL_INFORMATION) + sizeof(ULONG) + 8];
        UNICODE_STRING valueName;
        ULONG resultLength = 0;

        RtlInitUnicodeString(&valueName, FNC_REG_VALUE_SWAP_W);
        if (NT_SUCCESS(ZwQueryValueKey(key, &valueName, KeyValuePartialInformation,
                                       buffer, sizeof(buffer), &resultLength))) {
            PKEY_VALUE_PARTIAL_INFORMATION info = (PKEY_VALUE_PARTIAL_INFORMATION)buffer;
            if (info->Type == REG_DWORD && info->DataLength >= sizeof(ULONG)) {
                ULONG stored = 0;
                RtlCopyMemory(&stored, info->Data, sizeof(stored));
                value = stored ? 1u : 0u;
            }
        }
        ZwClose(key);
    }
    return value;
}

static VOID FncSaveSwapSetting(ULONG value)
{
    HANDLE key = NULL;
    NTSTATUS status = FncOpenParametersKey(KEY_SET_VALUE, &key);

    if (!NT_SUCCESS(status)) {
        UNICODE_STRING keyPath;
        OBJECT_ATTRIBUTES oa;
        ULONG disposition = 0;

        RtlInitUnicodeString(&keyPath, FNC_REG_PARAMETERS_W);
        InitializeObjectAttributes(&oa, &keyPath, OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE, NULL, NULL);
        status = ZwCreateKey(&key, KEY_SET_VALUE | KEY_QUERY_VALUE, &oa, 0, NULL,
                             REG_OPTION_NON_VOLATILE, &disposition);
    }

    if (NT_SUCCESS(status) && key != NULL) {
        UNICODE_STRING valueName;
        ULONG stored = value ? 1u : 0u;

        RtlInitUnicodeString(&valueName, FNC_REG_VALUE_SWAP_W);
        ZwSetValueKey(key, &valueName, 0, REG_DWORD, &stored, sizeof(stored));
        ZwClose(key);
    }
}

/* ------------------------------------------------------------------------- */
/* HID report delivery                                                       */
/* ------------------------------------------------------------------------- */

/*
 * Prefix an interface symbolic link with \??\ and normalize the Win32 \\?\ form.
 * Caller frees the returned buffer with ExFreePoolWithTag(..., FNC_POOL_TAG).
 */
static NTSTATUS FncBuildObjectPath(PCWSTR interfacePath, PWSTR *outPath)
{
    SIZE_T len = FncWcsLen(interfacePath);
    SIZE_T skip = 0;
    PWSTR buffer;

    buffer = (PWSTR)ExAllocatePool2(POOL_FLAG_NON_PAGED, (len + 8) * sizeof(WCHAR), FNC_POOL_TAG);
    if (buffer == NULL) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    /* Normalize \\?\..., \??\... and leading \\... to a single \??\ prefix. */
    if (len >= 4 && interfacePath[0] == L'\\' && interfacePath[1] == L'\\' &&
        interfacePath[2] == L'?' && interfacePath[3] == L'\\') {
        skip = 4;
    } else if (len >= 4 && interfacePath[0] == L'\\' && interfacePath[1] == L'?' &&
               interfacePath[2] == L'?' && interfacePath[3] == L'\\') {
        skip = 4;
    } else if (len >= 2 && interfacePath[0] == L'\\' && interfacePath[1] == L'\\') {
        skip = 2;
    }

    buffer[0] = L'\\';
    buffer[1] = L'?';
    buffer[2] = L'?';
    buffer[3] = L'\\';
    RtlCopyMemory(buffer + 4, interfacePath + skip, (len - skip + 1) * sizeof(WCHAR));
    *outPath = buffer;
    return STATUS_SUCCESS;
}

/*
 * Open one HID collection interface, verify it is the X12 keyboard, query its
 * HID caps and send the vendor output report.
 *
 * Returns STATUS_SUCCESS only when IOCTL_HID_SET_OUTPUT_REPORT succeeded.
 */
static NTSTATUS FncTrySendToInterface(PCWSTR interfacePath, ULONG swapState)
{
    PWSTR fullPath = NULL;
    UNICODE_STRING objectName;
    OBJECT_ATTRIBUTES oa;
    IO_STATUS_BLOCK iosb;
    HANDLE handle = NULL;
    NTSTATUS status;
    NTSTATUS result = STATUS_UNSUCCESSFUL;
    PVOID preparsed = NULL;
    PUCHAR report = NULL;
    HID_COLLECTION_INFORMATION info;
    HIDP_CAPS caps;
    SIZE_T i;

    status = FncBuildObjectPath(interfacePath, &fullPath);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    RtlInitUnicodeString(&objectName, fullPath);
    InitializeObjectAttributes(&oa, &objectName,
                               OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE, NULL, NULL);

    /* Read/write first, then write-only (same fallback sequence as user mode). */
    status = ZwCreateFile(&handle,
                          GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE,
                          &oa, &iosb, NULL, FILE_ATTRIBUTE_NORMAL,
                          FILE_SHARE_READ | FILE_SHARE_WRITE,
                          FILE_OPEN,
                          FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
                          NULL, 0);
    if (!NT_SUCCESS(status)) {
        status = ZwCreateFile(&handle,
                              GENERIC_WRITE | SYNCHRONIZE,
                              &oa, &iosb, NULL, FILE_ATTRIBUTE_NORMAL,
                              FILE_SHARE_READ | FILE_SHARE_WRITE,
                              FILE_OPEN,
                              FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
                              NULL, 0);
    }
    ExFreePoolWithTag(fullPath, FNC_POOL_TAG);

    if (!NT_SUCCESS(status)) {
        return status;
    }

    /* Verify VID/PID through the collection information IOCTL (METHOD_BUFFERED). */
    RtlZeroMemory(&info, sizeof(info));
    status = ZwDeviceIoControlFile(handle, NULL, NULL, NULL, &iosb,
                                   IOCTL_HID_GET_COLLECTION_INFORMATION,
                                   NULL, 0, &info, sizeof(info));
    if (!NT_SUCCESS(status)) {
        result = status;
        goto Exit;
    }
    if (info.VendorID != FNC_X12_VENDOR_ID || info.ProductID != FNC_X12_PRODUCT_ID) {
        result = STATUS_NO_SUCH_DEVICE;
        goto Exit;
    }
    if (info.DescriptorSize == 0 || info.DescriptorSize > FNC_MAX_PREPARSED_SIZE) {
        result = STATUS_INVALID_BUFFER_SIZE;
        goto Exit;
    }

    /* Preparsed data must live in nonpaged pool (IOCTL_HID_GET_COLLECTION_DESCRIPTOR). */
    preparsed = ExAllocatePool2(POOL_FLAG_NON_PAGED, info.DescriptorSize, FNC_POOL_TAG);
    if (preparsed == NULL) {
        result = STATUS_INSUFFICIENT_RESOURCES;
        goto Exit;
    }
    RtlZeroMemory(preparsed, info.DescriptorSize);

    status = ZwDeviceIoControlFile(handle, NULL, NULL, NULL, &iosb,
                                   IOCTL_HID_GET_COLLECTION_DESCRIPTOR,
                                   NULL, 0, preparsed, info.DescriptorSize);
    if (!NT_SUCCESS(status)) {
        result = status;
        goto Exit;
    }

    RtlZeroMemory(&caps, sizeof(caps));
    if (HidP_GetCaps((PHIDP_PREPARSED_DATA)preparsed, &caps) != HIDP_STATUS_SUCCESS) {
        result = STATUS_UNSUCCESSFUL;
        goto Exit;
    }
    if (caps.OutputReportByteLength < 3 || caps.OutputReportByteLength > FNC_MAX_REPORT_SIZE) {
        result = STATUS_INVALID_BUFFER_SIZE;
        goto Exit;
    }

    report = (PUCHAR)ExAllocatePool2(POOL_FLAG_NON_PAGED, caps.OutputReportByteLength, FNC_POOL_TAG);
    if (report == NULL) {
        result = STATUS_INSUFFICIENT_RESOURCES;
        goto Exit;
    }

    /* Output report: [0] = report ID 0x09, [1] = command 0xB4, [2] = 0x01/0x02. */
    for (i = 0; i < caps.OutputReportByteLength; i++) {
        report[i] = 0;
    }
    report[0] = FNC_X12_REPORT_ID;
    report[1] = FNC_X12_CMD_SWAP;
    report[2] = swapState ? FNC_X12_VALUE_SWAPPED : FNC_X12_VALUE_NORMAL;

    status = ZwDeviceIoControlFile(handle, NULL, NULL, NULL, &iosb,
                                   IOCTL_HID_SET_OUTPUT_REPORT,
                                   report, caps.OutputReportByteLength, NULL, 0);
    result = NT_SUCCESS(status) ? STATUS_SUCCESS : status;

Exit:
    if (report != NULL) {
        ExFreePoolWithTag(report, FNC_POOL_TAG);
    }
    if (preparsed != NULL) {
        ExFreePoolWithTag(preparsed, FNC_POOL_TAG);
    }
    ZwClose(handle);
    return result;
}

/* Caller holds g_Lock. */
static VOID FncRefreshPresenceLocked(VOID)
{
    BOOLEAN present = FALSE;
    PWSTR list = NULL;
    NTSTATUS status = IoGetDeviceInterfaces((LPGUID)&g_HidInterfaceClassGuid, NULL, 0, &list);

    if (NT_SUCCESS(status) && list != NULL) {
        PCWSTR p = list;
        while (*p != L'\0') {
            if (FncIsTargetName(p)) {
                present = TRUE;
                break;
            }
            p += FncWcsLen(p) + 1;
        }
        ExFreePool(list);
    }

    g_KeyboardPresent = present ? 1u : 0u;
    if (!present) {
        g_AppliedOk = 0;
        g_AppliedState = FNC_STATE_UNKNOWN;
        g_LastStatus = STATUS_DEVICE_NOT_CONNECTED;
    }
}

/* Caller holds g_Lock. Enumerates HID interfaces and sends the desired state. */
static VOID FncApplyStateLocked(VOID)
{
    ULONG pass;
    PWSTR list = NULL;
    BOOLEAN present = FALSE;
    BOOLEAN sent = FALSE;
    NTSTATUS last = STATUS_DEVICE_NOT_CONNECTED;
    NTSTATUS status = IoGetDeviceInterfaces((LPGUID)&g_HidInterfaceClassGuid, NULL, 0, &list);

    if (!NT_SUCCESS(status) || list == NULL) {
        if (list != NULL) {
            ExFreePool(list);
        }
        g_KeyboardPresent = 0;
        g_AppliedOk = 0;
        g_AppliedState = FNC_STATE_UNKNOWN;
        g_LastStatus = NT_SUCCESS(status) ? STATUS_DEVICE_NOT_CONNECTED : status;
        return;
    }

    {
        PCWSTR p = list;
        while (*p != L'\0') {
            if (FncIsTargetName(p)) {
                present = TRUE;
                break;
            }
            p += FncWcsLen(p) + 1;
        }
    }

    for (pass = 0; pass < 3 && !sent; pass++) {
        PCWSTR p = list;
        while (*p != L'\0') {
            if (FncIsTargetName(p) && FncPathPriority(p) == pass) {
                NTSTATUS s = FncTrySendToInterface(p, g_SwapEnabled);
                if (NT_SUCCESS(s)) {
                    sent = TRUE;
                    last = STATUS_SUCCESS;
                    break;
                }
                last = s;
            }
            p += FncWcsLen(p) + 1;
        }
    }

    ExFreePool(list);

    g_KeyboardPresent = present ? 1u : 0u;
    if (sent) {
        g_AppliedOk = 1;
        g_AppliedState = g_SwapEnabled;
        g_LastStatus = STATUS_SUCCESS;
    } else {
        g_AppliedOk = 0;
        g_AppliedState = FNC_STATE_UNKNOWN;
        g_LastStatus = last;
    }
}

static VOID FncFillStatus(PFNC_STATUS statusOut)
{
    RtlZeroMemory(statusOut, sizeof(*statusOut));
    statusOut->Size = sizeof(FNC_STATUS);
    statusOut->Version = FNC_STATUS_VERSION;
    statusOut->SwapEnabled = g_SwapEnabled;
    statusOut->KeyboardPresent = g_KeyboardPresent;
    statusOut->AppliedOk = g_AppliedOk;
    statusOut->AppliedState = g_AppliedState;
    statusOut->LastStatus = (ULONG)g_LastStatus;
    statusOut->Flags = 0;
}

/* ------------------------------------------------------------------------- */
/* Worker thread: re-apply with retries after attach / remove / resume       */
/* ------------------------------------------------------------------------- */

static VOID FncWorkerThread(PVOID context)
{
    UNREFERENCED_PARAMETER(context);

    for (;;) {
        ULONG attempt;

        KeWaitForSingleObject(&g_WorkEvent, Executive, KernelMode, FALSE, NULL);
        KeClearEvent(&g_WorkEvent);

        if (InterlockedCompareExchange(&g_StopWorker, 0, 0) != 0) {
            break;
        }

        for (attempt = 0; attempt < FNC_WORKER_RETRIES; attempt++) {
            BOOLEAN done;
            LARGE_INTEGER interval;

            if (InterlockedCompareExchange(&g_StopWorker, 0, 0) != 0) {
                goto Exit;
            }

            KeWaitForSingleObject(&g_Lock, Executive, KernelMode, FALSE, NULL);
            FncApplyStateLocked();
            done = (g_AppliedOk != 0) || (g_KeyboardPresent == 0 && attempt >= 1);
            KeReleaseMutex(&g_Lock, FALSE);

            if (done) {
                break;
            }

            /* Relative wait: 200 ms (100 ns units, negative = relative). */
            interval.QuadPart = -(LONGLONG)(FNC_WORKER_RETRY_MS * 10000u);
            KeDelayExecutionThread(KernelMode, FALSE, &interval);
        }
    }

Exit:
    PsTerminateSystemThread(STATUS_SUCCESS);
}

/*
 * Device interface change callback. Runs on a system worker thread at
 * PASSIVE_LEVEL; only signals the worker to keep the callback short.
 */
static NTSTATUS FncInterfaceNotification(PVOID notification, PVOID context)
{
    PDEVICE_INTERFACE_CHANGE_NOTIFICATION change =
        (PDEVICE_INTERFACE_CHANGE_NOTIFICATION)notification;

    UNREFERENCED_PARAMETER(context);

    if (change == NULL || change->SymbolicLinkName == NULL ||
        change->SymbolicLinkName->Buffer == NULL) {
        return STATUS_SUCCESS;
    }

    if (IsEqualGUID((LPGUID)&change->Event, (LPGUID)&g_DeviceInterfaceArrivalGuid) ||
        IsEqualGUID((LPGUID)&change->Event, (LPGUID)&g_DeviceInterfaceRemovalGuid)) {

        SIZE_T chars = change->SymbolicLinkName->Length / sizeof(WCHAR);
        if (FncIsTargetNameN(change->SymbolicLinkName->Buffer, chars)) {
            KeSetEvent(&g_WorkEvent, IO_NO_INCREMENT, FALSE);
        }
    }
    return STATUS_SUCCESS;
}

/* ------------------------------------------------------------------------- */
/* IRP dispatch                                                              */
/* ------------------------------------------------------------------------- */

static NTSTATUS FncCreateClose(PDEVICE_OBJECT deviceObject, PIRP irp)
{
    UNREFERENCED_PARAMETER(deviceObject);
    irp->IoStatus.Status = STATUS_SUCCESS;
    irp->IoStatus.Information = 0;
    IoCompleteRequest(irp, IO_NO_INCREMENT);
    return STATUS_SUCCESS;
}

static NTSTATUS FncDeviceControl(PDEVICE_OBJECT deviceObject, PIRP irp)
{
    PIO_STACK_LOCATION stack = IoGetCurrentIrpStackLocation(irp);
    ULONG code = stack->Parameters.DeviceIoControl.IoControlCode;
    ULONG inLen = stack->Parameters.DeviceIoControl.InputBufferLength;
    ULONG outLen = stack->Parameters.DeviceIoControl.OutputBufferLength;
    PVOID buffer = irp->AssociatedIrp.SystemBuffer;
    NTSTATUS status = STATUS_INVALID_DEVICE_REQUEST;
    ULONG_PTR info = 0;
    BOOLEAN retry = FALSE;

    UNREFERENCED_PARAMETER(deviceObject);

    switch (code) {
    case IOCTL_FNC_GET_STATUS:
        if (buffer == NULL || outLen < sizeof(FNC_STATUS)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        KeWaitForSingleObject(&g_Lock, Executive, KernelMode, FALSE, NULL);
        FncRefreshPresenceLocked();
        FncFillStatus((PFNC_STATUS)buffer);
        KeReleaseMutex(&g_Lock, FALSE);
        info = sizeof(FNC_STATUS);
        status = STATUS_SUCCESS;
        break;

    case IOCTL_FNC_SET_SWAP: {
        ULONG value;

        if (buffer == NULL || inLen < sizeof(ULONG)) {
            status = STATUS_INVALID_PARAMETER;
            break;
        }
        if (outLen < sizeof(FNC_STATUS)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        RtlCopyMemory(&value, buffer, sizeof(value));
        if (value > 1) {
            status = STATUS_INVALID_PARAMETER;
            break;
        }

        KeWaitForSingleObject(&g_Lock, Executive, KernelMode, FALSE, NULL);
        g_SwapEnabled = value;
        FncSaveSwapSetting(value);
        FncApplyStateLocked();
        FncFillStatus((PFNC_STATUS)buffer);
        retry = (g_AppliedOk == 0);
        KeReleaseMutex(&g_Lock, FALSE);

        if (retry) {
            KeSetEvent(&g_WorkEvent, IO_NO_INCREMENT, FALSE);
        }
        info = sizeof(FNC_STATUS);
        status = STATUS_SUCCESS;
        break;
    }

    case IOCTL_FNC_REAPPLY:
        if (buffer == NULL || outLen < sizeof(FNC_STATUS)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        KeWaitForSingleObject(&g_Lock, Executive, KernelMode, FALSE, NULL);
        FncApplyStateLocked();
        FncFillStatus((PFNC_STATUS)buffer);
        retry = (g_AppliedOk == 0);
        KeReleaseMutex(&g_Lock, FALSE);

        if (retry) {
            KeSetEvent(&g_WorkEvent, IO_NO_INCREMENT, FALSE);
        }
        info = sizeof(FNC_STATUS);
        status = STATUS_SUCCESS;
        break;

    default:
        break;
    }

    irp->IoStatus.Status = status;
    irp->IoStatus.Information = info;
    IoCompleteRequest(irp, IO_NO_INCREMENT);
    return status;
}

/* ------------------------------------------------------------------------- */
/* Load / unload                                                             */
/* ------------------------------------------------------------------------- */

static VOID FncUnload(PDRIVER_OBJECT driverObject)
{
    UNICODE_STRING symLink;

    UNREFERENCED_PARAMETER(driverObject);

    if (g_NotificationEntry != NULL) {
        IoUnregisterPlugPlayNotification(g_NotificationEntry);
        g_NotificationEntry = NULL;
    }

    InterlockedExchange(&g_StopWorker, 1);
    KeSetEvent(&g_WorkEvent, IO_NO_INCREMENT, FALSE);

    if (g_WorkerThread != NULL) {
        KeWaitForSingleObject(g_WorkerThread, Executive, KernelMode, FALSE, NULL);
        ObDereferenceObject(g_WorkerThread);
        g_WorkerThread = NULL;
    }

    RtlInitUnicodeString(&symLink, FNC_SYMLINK_NAME_W);
    IoDeleteSymbolicLink(&symLink);

    if (g_DeviceObject != NULL) {
        IoDeleteDevice(g_DeviceObject);
        g_DeviceObject = NULL;
    }
}

NTSTATUS DriverEntry(PDRIVER_OBJECT driverObject, PUNICODE_STRING registryPath)
{
    UNICODE_STRING deviceName;
    UNICODE_STRING symLink;
    PDEVICE_OBJECT deviceObject = NULL;
    HANDLE threadHandle = NULL;
    NTSTATUS status;

    UNREFERENCED_PARAMETER(registryPath);

    KeInitializeMutex(&g_Lock, 0);
    KeInitializeEvent(&g_WorkEvent, NotificationEvent, FALSE);
    g_SwapEnabled = FncLoadSwapSetting();

    RtlInitUnicodeString(&deviceName, FNC_DEVICE_NAME_W);
    status = IoCreateDeviceSecure(driverObject, 0, &deviceName,
                                  FILE_DEVICE_UNKNOWN, FILE_DEVICE_SECURE_OPEN, FALSE,
                                  &SDDL_DEVOBJ_SYS_ALL_ADM_RWX_WORLD_RWX_RES_RWX,
                                  NULL, &deviceObject);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    g_DeviceObject = deviceObject;
    deviceObject->Flags |= DO_BUFFERED_IO;
    deviceObject->Flags &= ~DO_DEVICE_INITIALIZING;

    RtlInitUnicodeString(&symLink, FNC_SYMLINK_NAME_W);
    status = IoCreateSymbolicLink(&symLink, &deviceName);
    if (!NT_SUCCESS(status)) {
        IoDeleteDevice(deviceObject);
        g_DeviceObject = NULL;
        return status;
    }

    driverObject->MajorFunction[IRP_MJ_CREATE] = FncCreateClose;
    driverObject->MajorFunction[IRP_MJ_CLOSE] = FncCreateClose;
    driverObject->MajorFunction[IRP_MJ_CLEANUP] = FncCreateClose;
    driverObject->MajorFunction[IRP_MJ_DEVICE_CONTROL] = FncDeviceControl;
    driverObject->DriverUnload = FncUnload;

    /* Start the retry worker before notifications can fire. */
    status = PsCreateSystemThread(&threadHandle, THREAD_ALL_ACCESS, NULL, NULL, NULL,
                                  FncWorkerThread, NULL);
    if (!NT_SUCCESS(status)) {
        IoDeleteSymbolicLink(&symLink);
        IoDeleteDevice(deviceObject);
        g_DeviceObject = NULL;
        return status;
    }
    ObReferenceObjectByHandle(threadHandle, THREAD_ALL_ACCESS, NULL, KernelMode,
                              (PVOID *)&g_WorkerThread, NULL);
    ZwClose(threadHandle);

    /*
     * Register for HID interface arrival/removal. If registration fails the
     * driver stays usable for on-demand toggles and the tray's resume reapply.
     */
    status = IoRegisterPlugPlayNotification(EventCategoryDeviceInterfaceChange,
                                            PNPNOTIFY_DEVICE_INTERFACE_INCLUDE_EXISTING_INTERFACES,
                                            (PVOID)&g_HidInterfaceClassGuid,
                                            driverObject,
                                            FncInterfaceNotification,
                                            NULL,
                                            &g_NotificationEntry);
    if (!NT_SUCCESS(status)) {
        g_NotificationEntry = NULL;
    }

    /* Apply the persisted state to a keyboard that is already attached. */
    KeSetEvent(&g_WorkEvent, IO_NO_INCREMENT, FALSE);

    return STATUS_SUCCESS;
}
