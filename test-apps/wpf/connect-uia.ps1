# Dot-source this from a WPF fixture, then call Connect-UiaProvider from the
# window's ContentRendered handler, before reporting the fixture ready.
#
# WPF builds its UIA provider when the first WM_GETOBJECT arrives: the UI
# thread loads the UI Automation assemblies and creates the root peer inside
# that message. On a cold CI runner this can outlast xa11y's 2 s UIA
# connection timeout, and a search of the desktop connects to every window it
# passes. A painted window is therefore not yet a reachable one.
Add-Type -Namespace Xa11y -Name Native -MemberDefinition @'
[DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern IntPtr SendMessageW(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
'@

# Ask the window for its provider exactly as UIA does, and return how many
# milliseconds it took. Runs on the UI thread, so it finishes before any
# client's request is answered.
function Connect-UiaProvider([Windows.Window]$window) {
    $wmGetObject = 0x003D
    $uiaRootObjectId = -25
    $hwnd = (New-Object Windows.Interop.WindowInteropHelper $window).Handle
    $elapsed = [Diagnostics.Stopwatch]::StartNew()
    $provider = [Xa11y.Native]::SendMessageW(
        $hwnd, $wmGetObject, [IntPtr]::Zero, [IntPtr]$uiaRootObjectId)
    if ($provider -eq [IntPtr]::Zero) {
        throw 'the WPF window returned no UIA provider for WM_GETOBJECT'
    }
    $elapsed.ElapsedMilliseconds
}
