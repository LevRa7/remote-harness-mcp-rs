// UMDF2 + Microsoft Virtual HID Framework (VHF) driver for Remote Harness MCP.
// Exposes a composite Absolute Mouse + Boot Keyboard HID device controlled
// exclusively by rhm-input-broker (LocalSystem / Administrators) via IOCTL.

#include "rhm_vhid.h"

EVT_WDF_DRIVER_DEVICE_ADD          RhmVhidEvtDeviceAdd;
EVT_WDF_DEVICE_PREPARE_HARDWARE    RhmVhidEvtPrepareHardware;
EVT_WDF_DEVICE_RELEASE_HARDWARE    RhmVhidEvtReleaseHardware;
EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL RhmVhidEvtIoDeviceControl;

NTSTATUS
DriverEntry(
    _In_ PDRIVER_OBJECT  DriverObject,
    _In_ PUNICODE_STRING RegistryPath
)
{
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, RhmVhidEvtDeviceAdd);
    return WdfDriverCreate(
        DriverObject,
        RegistryPath,
        WDF_NO_OBJECT_ATTRIBUTES,
        &config,
        WDF_NO_HANDLE
    );
}

NTSTATUS
RhmVhidEvtDeviceAdd(
    _In_    WDFDRIVER       Driver,
    _Inout_ PWDFDEVICE_INIT DeviceInit
)
{
    UNREFERENCED_PARAMETER(Driver);

    WDF_PNPPOWER_EVENT_CALLBACKS pnpCallbacks;
    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpCallbacks);
    pnpCallbacks.EvtDevicePrepareHardware = RhmVhidEvtPrepareHardware;
    pnpCallbacks.EvtDeviceReleaseHardware = RhmVhidEvtReleaseHardware;
    WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpCallbacks);

    WDF_OBJECT_ATTRIBUTES deviceAttrs;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&deviceAttrs, RHM_VHID_DEVICE_CONTEXT);

    WDFDEVICE device = NULL;
    NTSTATUS status = WdfDeviceCreate(&DeviceInit, &deviceAttrs, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    DECLARE_CONST_UNICODE_STRING(symLink, RHM_VHID_SYMBOLIC_LINK);
    status = WdfDeviceCreateSymbolicLink(device, &symLink);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_IO_QUEUE_CONFIG queueConfig;
    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queueConfig, WdfIoQueueDispatchSequential);
    queueConfig.EvtIoDeviceControl = RhmVhidEvtIoDeviceControl;

    status = WdfIoQueueCreate(device, &queueConfig, WDF_NO_OBJECT_ATTRIBUTES, NULL);
    return status;
}

NTSTATUS
RhmVhidEvtPrepareHardware(
    _In_ WDFDEVICE    Device,
    _In_ WDFCMRESLIST ResourcesRaw,
    _In_ WDFCMRESLIST ResourcesTranslated
)
{
    UNREFERENCED_PARAMETER(ResourcesRaw);
    UNREFERENCED_PARAMETER(ResourcesTranslated);

    PRHM_VHID_DEVICE_CONTEXT ctx = RhmVhidGetDeviceContext(Device);
    if (ctx->VhfHandle != NULL) {
        return STATUS_SUCCESS;
    }

    VHF_CONFIG vhfConfig;
    VHF_CONFIG_INIT(
        &vhfConfig,
        WdfDeviceWdmGetDeviceObject(Device),
        (USHORT)sizeof(g_RhmVhidReportDescriptor),
        (PUCHAR)g_RhmVhidReportDescriptor
    );
    vhfConfig.VendorID = 0x1209;   // pid.codes open-source test VID placeholder
    vhfConfig.ProductID = 0x5248;  // "RH"
    vhfConfig.VersionNumber = 0x0100;

    NTSTATUS status = VhfCreate(&vhfConfig, &ctx->VhfHandle);
    if (!NT_SUCCESS(status)) {
        ctx->VhfHandle = NULL;
        return status;
    }

    status = VhfStart(ctx->VhfHandle);
    if (!NT_SUCCESS(status)) {
        VhfDelete(ctx->VhfHandle, TRUE);
        ctx->VhfHandle = NULL;
        return status;
    }

    return STATUS_SUCCESS;
}

NTSTATUS
RhmVhidEvtReleaseHardware(
    _In_ WDFDEVICE    Device,
    _In_ WDFCMRESLIST ResourcesTranslated
)
{
    UNREFERENCED_PARAMETER(ResourcesTranslated);

    PRHM_VHID_DEVICE_CONTEXT ctx = RhmVhidGetDeviceContext(Device);
    if (ctx->VhfHandle != NULL) {
        VhfDelete(ctx->VhfHandle, TRUE);
        ctx->VhfHandle = NULL;
    }
    return STATUS_SUCCESS;
}

VOID
RhmVhidEvtIoDeviceControl(
    _In_ WDFQUEUE   Queue,
    _In_ WDFREQUEST Request,
    _In_ size_t     OutputBufferLength,
    _In_ size_t     InputBufferLength,
    _In_ ULONG      IoControlCode
)
{
    UNREFERENCED_PARAMETER(OutputBufferLength);

    if (IoControlCode != IOCTL_RHM_VHID_SUBMIT_REPORT) {
        WdfRequestComplete(Request, STATUS_INVALID_DEVICE_REQUEST);
        return;
    }

    if (InputBufferLength != sizeof(RHM_VHID_MOUSE_REPORT) &&
        InputBufferLength != sizeof(RHM_VHID_KEYBOARD_REPORT)) {
        WdfRequestComplete(Request, STATUS_INVALID_BUFFER_SIZE);
        return;
    }

    WDFDEVICE device = WdfIoQueueGetDevice(Queue);
    PRHM_VHID_DEVICE_CONTEXT ctx = RhmVhidGetDeviceContext(device);
    if (ctx->VhfHandle == NULL) {
        WdfRequestComplete(Request, STATUS_DEVICE_NOT_READY);
        return;
    }

    PVOID inBuf = NULL;
    size_t bufLen = 0;
    NTSTATUS status = WdfRequestRetrieveInputBuffer(Request, InputBufferLength, &inBuf, &bufLen);
    if (!NT_SUCCESS(status) || inBuf == NULL) {
        WdfRequestComplete(Request, status);
        return;
    }

    PUCHAR reportBytes = (PUCHAR)inBuf;
    UCHAR reportId = reportBytes[0];
    if ((reportId == RHM_VHID_REPORT_ID_MOUSE && bufLen != sizeof(RHM_VHID_MOUSE_REPORT)) ||
        (reportId == RHM_VHID_REPORT_ID_KEYBOARD && bufLen != sizeof(RHM_VHID_KEYBOARD_REPORT)) ||
        (reportId != RHM_VHID_REPORT_ID_MOUSE && reportId != RHM_VHID_REPORT_ID_KEYBOARD)) {
        WdfRequestComplete(Request, STATUS_INVALID_PARAMETER);
        return;
    }

    HID_XFER_PACKET packet;
    RtlZeroMemory(&packet, sizeof(packet));
    packet.reportBuffer = reportBytes;
    packet.reportBufferLen = (ULONG)bufLen;
    packet.reportId = reportId;

    status = VhfReadReportSubmit(ctx->VhfHandle, &packet);
    WdfRequestCompleteWithInformation(Request, status, NT_SUCCESS(status) ? bufLen : 0);
}
