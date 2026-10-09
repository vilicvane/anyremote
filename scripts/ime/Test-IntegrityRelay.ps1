#Requires -Version 7.0
param(
 [Parameter(Mandatory)][string]$PipeName,
 [Parameter(Mandatory)][string]$Ready,
 [Parameter(Mandatory)][string]$Out
)
# Run as Medium in the lab. The separately launched High broker authenticates
# this exact process and owns the selected fixture; it has no network listener.
$ErrorActionPreference='Stop'
if($env:COMPUTERNAME -cne 'ANYREMOTE-LAB'){throw 'Dedicated VM only'}
if(Test-Path $Ready){throw 'Fresh controller record required'}
$records=[Collections.Generic.List[object]]::new()
$pipe=[IO.Pipes.NamedPipeClientStream]::new('.', $PipeName, [IO.Pipes.PipeDirection]::InOut, [IO.Pipes.PipeOptions]::Asynchronous)
function ReadReply {
 $buffer=[byte[]]::new(262144)
 $n=$pipe.ReadAsync($buffer,0,$buffer.Length).WaitAsync([TimeSpan]::FromSeconds(15)).GetAwaiter().GetResult()
 if(-not $n -or -not $pipe.IsMessageComplete){throw 'Incomplete broker reply'}
 [Text.Encoding]::UTF8.GetString($buffer,0,$n)|ConvertFrom-Json
}
function Request($value){
 $bytes=[Text.Encoding]::UTF8.GetBytes(($value|ConvertTo-Json -Depth 10 -Compress))
 $pipe.WriteAsync($bytes,0,$bytes.Length).WaitAsync([TimeSpan]::FromSeconds(5)).GetAwaiter().GetResult()
 ReadReply
}
function InvokeIme($value){Request @{kind='invoke';operation=$value}}
function Check([bool]$ok,[string]$why){if(-not $ok){throw $why}}
function Record([string]$name,$value){$records.Add(@{case=$name;passed=$true;data=$value})}
function Units([string]$text){@($text.ToCharArray()|ForEach-Object{[int]$_})}
function Snapshot{InvokeIme @{kind='snapshot'}}
function Begin([int]$id){$c=(Snapshot).reply.context;$r=InvokeIme @{kind='begin';context=$c.epoch;composition=$id};Check $r.reply.accepted $r.reply.detail;$r}
function Update([int]$id,[string]$text,[int]$serial=1,[int]$cursor=-1){
 if($cursor -lt 0){$cursor=$text.Length}
 $r=InvokeIme @{kind='update';composition=$id;serial=$serial;preedit=@{text=(Units $text);cursor=$cursor;attributes=@(0)*$text.Length}}
 Check $r.reply.accepted $r.reply.detail;$r
}
try {
 @{pid=$PID;session=(Get-Process -Id $PID).SessionId;pipe=$PipeName}|ConvertTo-Json|Set-Content ($Ready+'.pending')
 [IO.File]::Move($Ready+'.pending',$Ready)
 $pipe.ConnectAsync(45000).GetAwaiter().GetResult();$pipe.ReadMode=[IO.Pipes.PipeTransmissionMode]::Message
 $initial=ReadReply
 Check ($initial.levels.controller -eq 8192 -and $initial.levels.broker -eq 12288 -and $initial.levels.target -eq 12288) 'Integrity levels differ'
 Check $initial.reply.context.supported 'Native TSF unavailable'
 Record 'medium-controller-high-broker-high-app' $initial.levels
 $base=$initial.text;$position=$initial.reply.context.selection[0]
 $null=Begin 100
 $first=Update 100 'ABC' 1 0
 $last=Update 100 'ABC' 2 3
 Check ($last.reply.context.composition -eq 100) 'Native composition missing'
 Check ($last.text -ceq $base.Insert($position,'ABC')) 'Native APP did not contain preedit'
 $a=$first.reply.context.caret;$b=$last.reply.context.caret
 Check ($a.Count -eq 4 -and $b.Count -eq 4 -and -not $first.reply.context.clipped -and -not $last.reply.context.clipped) 'Caret geometry unavailable'
 Check ($b[0] -gt $a[0] -and $b[1] -eq $a[1] -and $b[3] -gt $b[1]) 'Caret did not follow composition cursor'
 Record 'preedit-and-caret-through-medium-pipe' @{start=$a;end=$b;composition=$last.reply.context.composition;text=$last.text}
 $word='管理员输入😀'
 $r=InvokeIme @{kind='commit';composition=100;serial=3;text=(Units $word)}
 $expected=$base.Insert($position,$word)
 Check ($r.reply.accepted -and -not $r.reply.context.composition -and $r.text -ceq $expected) 'Commit failed'
 Record 'commit-unicode-through-medium-pipe' $r
 $null=Begin 101;$null=Update 101 '取消测试'
 $r=InvokeIme @{kind='cancel';composition=101;serial=2}
 Check ($r.reply.accepted -and -not $r.reply.context.composition -and $r.text -ceq $expected) 'Cancel changed committed text'
 Record 'cancel-preserves-committed-text' $r
 # Model client focus-loss cleanup before changing native focus, just as the
 # ordinary client cancels its owned composition when it loses keyboard focus.
 $null=Begin 102;$null=Update 102 '焦点取消'
 $r=InvokeIme @{kind='abort';composition=102}
 Check ($r.reply.accepted -and $r.text -ceq $expected) 'Focus-loss abort failed'
 $away=Request @{kind='focus';edit=$false}
 Check (-not $away.reply.context.supported -and -not $away.reply.context.composition) 'Button focus still advertises writable text'
 $back=Request @{kind='focus';edit=$true}
 Check ($back.reply.context.supported -and -not $back.reply.context.composition -and $back.text -ceq $expected) 'Focus return failed'
 Record 'focus-loss-cancel-and-refocus' @{away=$away;back=$back}
 $null=Begin 103;$null=Update 103 '断开取消'
 $r=Request @{kind='detach'}
 Check ($r.reply.accepted -and $r.text -ceq $expected) 'Detach did not cancel preedit'
 Record 'detach-cancels-preedit' $r
}catch{
 $records.Add(@{case='relay';passed=$false;error=$_.ToString();stack=$_.ScriptStackTrace})
}finally{
 $pipe.Dispose()
 $records|ConvertTo-Json -Depth 28|Set-Content ($Out+'.pending')
 [IO.File]::Move($Out+'.pending',$Out)
}
$records.ToArray()
