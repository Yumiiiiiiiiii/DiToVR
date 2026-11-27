[CmdletBinding()]
param(
    [switch]$Verify
)

$ErrorActionPreference = 'Stop'

function Get-SkillTree {
    param(
        [string]$Directory,
        [switch]$AllowMissing
    )

    $files = @{}
    if (-not (Test-Path -LiteralPath $Directory)) {
        if ($AllowMissing) { return $files }
        throw "Missing skill directory: $Directory"
    }

    $root = Get-Item -LiteralPath $Directory -Force
    if (-not $root.PSIsContainer -or ($root.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular directory: $Directory"
    }

    $pending = [Collections.Generic.Stack[string]]::new()
    $pending.Push($root.FullName)
    while ($pending.Count -gt 0) {
        foreach ($item in Get-ChildItem -LiteralPath $pending.Pop() -Force) {
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                throw "Reparse point in skill directory: $($item.FullName)"
            }
            if ($item.PSIsContainer) {
                $pending.Push($item.FullName)
            } else {
                $relativePath = $item.FullName.Substring($root.FullName.Length + 1).Replace('\', '/')
                $files.Add($relativePath, $item.FullName)
            }
        }
    }
    return $files
}

function Assert-SkillFiles {
    param(
        [string]$Directory,
        [hashtable]$Expected,
        [hashtable]$Actual,
        [switch]$AllowMissingOrChanged
    )

    foreach ($name in $Actual.Keys) {
        if (-not $Expected.ContainsKey($name)) {
            throw "Unlisted file: $Directory/$name"
        }
    }
    if ($AllowMissingOrChanged) { return }
    foreach ($name in $Expected.Keys) {
        if (-not $Actual.ContainsKey($name)) {
            throw "Missing file: $Directory/$name"
        }
        $hash = (Get-FileHash -LiteralPath $Actual[$name] -Algorithm SHA256).Hash
        if ($hash -ne $Expected[$name]) {
            throw "SHA-256 mismatch: $Directory/$name"
        }
    }
}

try {
    $repo = Split-Path -Parent $PSScriptRoot
    foreach ($relativePath in @('.agents', '.agents/skills', '.claude', '.claude/skills')) {
        $path = Join-Path $repo $relativePath
        if (Test-Path -LiteralPath $path) {
            $item = Get-Item -LiteralPath $path -Force
            if (-not $item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                throw "Expected a regular directory: $path"
            }
        }
    }

    $lockPath = Join-Path $repo '.agents/skills.lock.json'
    $lockFile = Get-Item -LiteralPath $lockPath -Force
    if ($lockFile.PSIsContainer -or ($lockFile.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular lock file: $lockPath"
    }
    $lock = Get-Content -LiteralPath $lockPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($lock.version -ne 1 -or -not $lock.skills) {
        throw "Expected a nonempty version 1 lock: $lockPath"
    }

    $skillNames = @{}
    $plans = foreach ($skill in $lock.skills) {
        if ($skill.name -cnotmatch '\A[a-z0-9]+(?:-[a-z0-9]+)*\z' -or $skillNames.ContainsKey($skill.name)) {
            throw "Invalid or duplicate skill name: $($skill.name)"
        }
        $skillNames.Add($skill.name, $true)
        $expected = @{}
        foreach ($file in $skill.files) {
            # Use portable relative paths with no traversal, wildcards or Windows device names.
            if ($file.path -notmatch '\A[a-z0-9_-]+(?:\.[a-z0-9_-]+)*(?:/[a-z0-9_-]+(?:\.[a-z0-9_-]+)*)*\z' -or
                $file.path -match '(?:^|/)(?:con|prn|aux|nul|com[0-9]|lpt[0-9])(?:[./]|$)' -or
                $expected.ContainsKey($file.path) -or $file.sha256 -notmatch '\A[0-9a-f]{64}\z') {
                throw "Invalid or duplicate lock entry: $($skill.name)/$($file.path)"
            }
            $expected.Add($file.path, $file.sha256)
        }
        if (-not $expected.ContainsKey('SKILL.md')) {
            throw "Lock entry is missing SKILL.md: $($skill.name)"
        }

        $source = Join-Path $repo ".agents/skills/$($skill.name)"
        $destination = Join-Path $repo ".claude/skills/$($skill.name)"
        $sourceFiles = Get-SkillTree $source
        Assert-SkillFiles $source $expected $sourceFiles
        $destinationFiles = Get-SkillTree $destination -AllowMissing:(-not $Verify)
        Assert-SkillFiles $destination $expected $destinationFiles -AllowMissingOrChanged:(-not $Verify)
        [PSCustomObject]@{
            Destination = $destination
            Expected = $expected
            SourceFiles = $sourceFiles
            DestinationFiles = $destinationFiles
        }
    }

    if (-not $Verify) {
        foreach ($plan in $plans) {
            foreach ($name in $plan.Expected.Keys) {
                $target = $plan.DestinationFiles[$name]
                if ($target -and (Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -eq $plan.Expected[$name]) {
                    continue
                }
                if (-not $target) { $target = Join-Path $plan.Destination $name }
                [void][IO.Directory]::CreateDirectory((Split-Path -Parent $target))
                [IO.File]::Copy($plan.SourceFiles[$name], $target, $true)
            }
            Assert-SkillFiles $plan.Destination $plan.Expected (Get-SkillTree $plan.Destination)
        }
    }

    $fileCount = 0
    foreach ($plan in $plans) { $fileCount += $plan.Expected.Count }
    Write-Output "Verified $($skillNames.Count) skills and $fileCount files in each tree."
    exit 0
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
