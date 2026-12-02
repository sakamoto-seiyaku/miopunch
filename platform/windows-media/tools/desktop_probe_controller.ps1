param([Parameter(Mandatory=$true)][string]$Root)
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$env:TEMP=$Root
$env:TMP=$Root

try { Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
public static class MioCubeProbeScene {
    [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left,Top,Right,Bottom; }
    private delegate bool EnumCallback(IntPtr hwnd,IntPtr parameter);
    [DllImport("user32.dll")] private static extern bool SetProcessDPIAware();
    [DllImport("user32.dll",SetLastError=true)] private static extern IntPtr OpenInputDesktop(uint flags,bool inherit,uint access);
    [DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)] private static extern bool GetUserObjectInformation(IntPtr handle,int index,StringBuilder name,uint size,out uint required);
    [DllImport("user32.dll")] private static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("user32.dll")] private static extern bool EnumWindows(EnumCallback callback,IntPtr parameter);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd,out uint pid);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] private static extern int GetWindowText(IntPtr hwnd,StringBuilder title,int size);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll",SetLastError=true)] private static extern bool SetWindowPos(IntPtr hwnd,IntPtr after,int x,int y,int width,int height,uint flags);
    [DllImport("user32.dll",SetLastError=true)] public static extern bool GetWindowRect(IntPtr hwnd,out Rect rectangle);
    [DllImport("user32.dll")] public static extern int GetSystemMetrics(int index);
    [DllImport("user32.dll",SetLastError=true)] private static extern bool PostMessage(IntPtr hwnd,uint message,IntPtr wparam,IntPtr lparam);
    public static string Unlocked() {
        SetProcessDPIAware();
        IntPtr desktop=OpenInputDesktop(0,false,1);
        if(desktop==IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error());
        try {
            var name=new StringBuilder(256); uint required;
            if(!GetUserObjectInformation(desktop,2,name,512,out required)) throw new Win32Exception(Marshal.GetLastWin32Error());
            if(name.ToString()!="Default") throw new InvalidOperationException("unlocked Default input desktop is required");
            return name.ToString();
        } finally { CloseDesktop(desktop); }
    }
    public static IntPtr Find(int pid) {
        IntPtr found=IntPtr.Zero;
        EnumWindows(delegate(IntPtr hwnd,IntPtr unused) {
            uint owner; GetWindowThreadProcessId(hwnd,out owner);
            if(owner==(uint)pid) {
                var title=new StringBuilder(256);GetWindowText(hwnd,title,title.Capacity);
                if(title.ToString()=="MioCube stream test") found=hwnd;
            }
            return true;
        },IntPtr.Zero);
        return found;
    }
    public static void ValidateOwner(IntPtr hwnd,int pid) {
        uint owner;GetWindowThreadProcessId(hwnd,out owner);
        if(owner!=(uint)pid) throw new InvalidOperationException("the fixture HWND no longer belongs to the original process");
    }
    public static void ShowFullScreen(IntPtr hwnd,int pid) {
        ValidateOwner(hwnd,pid);
        if(!SetWindowPos(hwnd,new IntPtr(-1),0,0,GetSystemMetrics(0),GetSystemMetrics(1),0x0040))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        SetForegroundWindow(hwnd);
    }
    public static void CloseOwned(IntPtr hwnd,int pid) {
        ValidateOwner(hwnd,pid);
        if(!PostMessage(hwnd,0x0010,IntPtr.Zero,IntPtr.Zero)) throw new Win32Exception(Marshal.GetLastWin32Error());
    }
}
'@ -ErrorAction Stop
} catch {
    @{status='failed';stage='compile_scene_helper';error=$_.Exception.ToString()}|
        ConvertTo-Json|Set-Content -LiteralPath (Join-Path $Root 'result.json') -Encoding UTF8
    exit 1
}

function Quoted([string]$Value) { return '"'+$Value+'"' }
function Start-Owned([string]$File,[string]$Arguments,[string]$Prefix) {
    $info=New-Object Diagnostics.ProcessStartInfo
    $info.FileName=$File
    $info.Arguments=$Arguments
    $info.WorkingDirectory=$Root
    $info.UseShellExecute=$false
    $info.CreateNoWindow=$true
    $info.RedirectStandardOutput=$true
    $info.RedirectStandardError=$true
    $process=New-Object Diagnostics.Process
    $process.StartInfo=$info
    if(!$process.Start()){throw 'owned process did not start'}
    return @{process=$process;stdout=$process.StandardOutput.ReadToEndAsync();stderr=$process.StandardError.ReadToEndAsync();prefix=$Prefix}
}
function Save-Owned($Owned) {
    $Owned.process.WaitForExit()
    [IO.File]::WriteAllText((Join-Path $Root ($Owned.prefix+'.stdout')),$Owned.stdout.Result)
    [IO.File]::WriteAllText((Join-Path $Root ($Owned.prefix+'.stderr')),$Owned.stderr.Result)
}
function Foreground-Owned([IntPtr]$Hwnd,[int]$ProcessId) {
    [MioCubeProbeScene]::ShowFullScreen($Hwnd,$ProcessId)
    $clock=[Diagnostics.Stopwatch]::StartNew()
    while([MioCubeProbeScene]::GetForegroundWindow() -ne $Hwnd) {
        if($clock.Elapsed.TotalSeconds -ge 10){throw 'owned test scene did not become the foreground window'}
        Start-Sleep -Milliseconds 50
    }
    $rectangle=New-Object MioCubeProbeScene+Rect
    if(![MioCubeProbeScene]::GetWindowRect($Hwnd,[ref]$rectangle)){throw 'cannot read owned test window rectangle'}
    $width=[MioCubeProbeScene]::GetSystemMetrics(0)
    $height=[MioCubeProbeScene]::GetSystemMetrics(1)
    if($rectangle.Left -ne 0 -or $rectangle.Top -ne 0 -or $rectangle.Right -ne $width -or $rectangle.Bottom -ne $height){
        throw 'owned test scene does not cover the full primary desktop'
    }
    return @{hwnd=$Hwnd.ToInt64();pid=$ProcessId;foreground=$true;rectangle=@(0,0,$width,$height)}
}

$report=@{status='failed';host='LAPTOP';codecs=@()}
$fixture=$null
$probe=$null
$hwnd=[IntPtr]::Zero
try {
    $report.inputDesktop=[MioCubeProbeScene]::Unlocked()
    $report.gpuDrivers=@(Get-CimInstance Win32_VideoController | Select-Object Name,DriverVersion,AdapterCompatibility,VideoProcessor)
    $powershell=Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $fixtureArguments='-NoLogo -NoProfile -STA -File '+(Quoted (Join-Path $Root 'windows_stream_fixture.ps1'))+' -Log '+(Quoted (Join-Path $Root 'fixture.jsonl'))
    $fixture=Start-Owned $powershell $fixtureArguments 'fixture'
    $report.fixturePid=$fixture.process.Id
    $clock=[Diagnostics.Stopwatch]::StartNew()
    while($hwnd -eq [IntPtr]::Zero) {
        if($fixture.process.HasExited){throw 'owned WPF fixture exited before showing its scene'}
        if($clock.Elapsed.TotalSeconds -ge 30){throw 'owned WPF fixture did not create its scene'}
        $hwnd=[MioCubeProbeScene]::Find($fixture.process.Id)
        Start-Sleep -Milliseconds 50
    }
    $report.scene=Foreground-Owned $hwnd $fixture.process.Id
    foreach($codec in @('av1','h264','hevc')) {
        $null=[MioCubeProbeScene]::Unlocked()
        $null=Foreground-Owned $hwnd $fixture.process.Id
        $arguments=(Quoted (Join-Path $Root 'runtime'))+' '+(Quoted (Join-Path $Root $codec))+' '+$codec
        $clock=[Diagnostics.Stopwatch]::StartNew()
        $probe=Start-Owned (Join-Path $Root 'desktop_codec_probe.exe') $arguments $codec
        if(!$probe.process.WaitForExit(45000)) {
            $probe.process.Kill();$probe.process.WaitForExit()
            Save-Owned $probe
            throw ('owned '+$codec+' backend probe exceeded 45 seconds')
        }
        Save-Owned $probe
        $exit=$probe.process.ExitCode
        $report.codecs+=@{codec=$codec;pid=$probe.process.Id;exit=$exit;seconds=$clock.Elapsed.TotalSeconds}
        $probe=$null
        if($exit -ne 0){throw ($codec+' real-desktop backend probe failed')}
    }
    $report.status='pass'
} catch {
    $report.error=$_.Exception.ToString()
    $report.scriptStack=$_.ScriptStackTrace
} finally {
    $errors=@()
    if($null -ne $probe -and !$probe.process.HasExited) {
        $probe.process.Kill();$probe.process.WaitForExit();Save-Owned $probe
        $errors+='terminated only the original owned probe process'
    }
    if($null -ne $fixture) {
        if(!$fixture.process.HasExited) {
            try {
                if($hwnd -eq [IntPtr]::Zero){throw 'owned fixture has no HWND for graceful close'}
                [MioCubeProbeScene]::CloseOwned($hwnd,$fixture.process.Id)
                if(!$fixture.process.WaitForExit(15000)){throw 'owned fixture did not close'}
            } catch {
                $errors+=$_.Exception.ToString()
                if(!$fixture.process.HasExited){$fixture.process.Kill();$fixture.process.WaitForExit()}
            }
        }
        Save-Owned $fixture
        $report.fixtureExit=$fixture.process.ExitCode
    }
    $report.cleanupErrors=$errors
    if($errors.Count -ne 0){$report.status='failed'}
    $report|ConvertTo-Json -Depth 15|Set-Content -LiteralPath (Join-Path $Root 'result.json') -Encoding UTF8
}
if($report.status -ne 'pass'){exit 1}
