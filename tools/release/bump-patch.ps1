Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
Push-Location $repoRoot
try {
    $status = @(git status --porcelain)
    if ($LASTEXITCODE -ne 0) {
        throw "git status failed with exit code $LASTEXITCODE"
    }
    if ($status.Count -gt 0) {
        throw "Working tree is not clean. Commit or stash changes before bumping the version."
    }

    $cargoTomlPath = Join-Path $repoRoot 'Cargo.toml'
    $raw = [System.IO.File]::ReadAllText($cargoTomlPath, [System.Text.UTF8Encoding]::new($false))
    $pattern = '(?ms)^(\[package\].*?^version\s*=\s*")(\d+)\.(\d+)\.(\d+)(")'
    $match = [regex]::Match($raw, $pattern)
    if (-not $match.Success) {
        throw "Could not find [package] version in Cargo.toml"
    }

    $major = [int]$match.Groups[2].Value
    $minor = [int]$match.Groups[3].Value
    $patch = [int]$match.Groups[4].Value
    $currentVersion = "$major.$minor.$patch"
    $nextVersion = "$major.$minor.$($patch + 1)"
    $tag = "v$nextVersion"

    $null = git rev-parse -q --verify "refs/tags/$tag" 2>$null
    if ($LASTEXITCODE -eq 0) {
        throw "Tag $tag already exists"
    }

    $updated = [regex]::Replace(
        $raw,
        $pattern,
        ('${1}' + $nextVersion + '${5}'),
        1
    )
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    [System.IO.File]::WriteAllText($cargoTomlPath, $updated, $utf8NoBom)

    $null = cargo metadata --format-version 1 --offline
    if ($LASTEXITCODE -ne 0) {
        throw "cargo metadata failed to refresh Cargo.lock (exit code $LASTEXITCODE)"
    }

    $changed = @(git diff --name-only | Sort-Object)
    if ($LASTEXITCODE -ne 0) {
        throw "git diff failed with exit code $LASTEXITCODE"
    }
    if ($changed.Count -ne 2 -or $changed[0] -ne 'Cargo.lock' -or $changed[1] -ne 'Cargo.toml') {
        throw "Unexpected files modified during version bump: $($changed -join ', ')"
    }

    git add Cargo.toml Cargo.lock
    if ($LASTEXITCODE -ne 0) {
        throw "git add failed with exit code $LASTEXITCODE"
    }
    git commit -m "release: $tag"
    if ($LASTEXITCODE -ne 0) {
        throw "git commit failed with exit code $LASTEXITCODE"
    }
    git tag $tag
    if ($LASTEXITCODE -ne 0) {
        throw "git tag failed with exit code $LASTEXITCODE"
    }

    $sha = (git rev-parse HEAD).Trim()
    Write-Output "Bumped $currentVersion -> $nextVersion"
    Write-Output "Commit: $sha"
    Write-Output "Tag:    $tag"
} finally {
    Pop-Location
}
