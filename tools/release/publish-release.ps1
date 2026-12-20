[CmdletBinding()]
param(
    [string]$Tag = '',
    [string]$RepoUrl = 'https://git.sis.jp/miyabisun/windows-link',
    [string]$RemoteHost = 'dev',
    [switch]$NoBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-ReportedVersion {
    param([Parameter(Mandatory)][string]$ExePath)

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = '--version'
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true

    $proc = [System.Diagnostics.Process]::Start($psi)
    if (-not $proc.WaitForExit(15000)) {
        try { $proc.Kill() } catch {}
        throw "$ExePath --version timed out"
    }
    $stdout = $proc.StandardOutput.ReadToEnd().Trim()
    $stderr = $proc.StandardError.ReadToEnd().Trim()
    if ($proc.ExitCode -ne 0) {
        throw "$ExePath --version failed with exit code $($proc.ExitCode): $stderr"
    }
    return $stdout
}

function Invoke-ForgejoLocalPublish {
    param(
        [Parameter(Mandatory)][string]$ApiReleasesUrl,
        [Parameter(Mandatory)][string]$ReleaseTag,
        [Parameter(Mandatory)][string[]]$FilePaths,
        [Parameter(Mandatory)][string]$Token
    )

    Add-Type -AssemblyName System.Net.Http
    [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.SecurityProtocolType]::Tls12

    $client = New-Object System.Net.Http.HttpClient
    $client.Timeout = [TimeSpan]::FromMinutes(5)
    $client.DefaultRequestHeaders.Authorization = New-Object System.Net.Http.Headers.AuthenticationHeaderValue('token', $Token)
    $client.DefaultRequestHeaders.UserAgent.ParseAdd('windows-link-release/1.0')
    try {
        $tagUrl = "$ApiReleasesUrl/tags/$([Uri]::EscapeDataString($ReleaseTag))"
        $getResp = $client.GetAsync($tagUrl).GetAwaiter().GetResult()
        if ([int]$getResp.StatusCode -eq 200) {
            $release = $getResp.Content.ReadAsStringAsync().GetAwaiter().GetResult() | ConvertFrom-Json
        } elseif ([int]$getResp.StatusCode -eq 404) {
            $payload = @{
                tag_name   = $ReleaseTag
                name       = $ReleaseTag
                draft      = $false
                prerelease = $false
            } | ConvertTo-Json -Compress
            $content = New-Object System.Net.Http.StringContent($payload, [System.Text.Encoding]::UTF8, 'application/json')
            $createResp = $client.PostAsync($ApiReleasesUrl, $content).GetAwaiter().GetResult()
            $createBody = $createResp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
            if (-not $createResp.IsSuccessStatusCode) {
                throw "Failed to create Forgejo release ($(([int]$createResp.StatusCode))): $createBody"
            }
            $release = $createBody | ConvertFrom-Json
        } else {
            $errBody = $getResp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
            throw "Failed to look up Forgejo release ($(([int]$getResp.StatusCode))): $errBody"
        }

        $releaseId = $release.id
        $assetsUrl = "$ApiReleasesUrl/$releaseId/assets"
        $listResp = $client.GetAsync($assetsUrl).GetAwaiter().GetResult()
        $listBody = $listResp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
        if (-not $listResp.IsSuccessStatusCode) {
            throw "Failed to list release assets ($(([int]$listResp.StatusCode))): $listBody"
        }
        $existingAssets = @($listBody | ConvertFrom-Json)

        $uploaded = @()
        foreach ($filePath in $FilePaths) {
            $fileName = [System.IO.Path]::GetFileName($filePath)
            foreach ($existing in @($existingAssets | Where-Object { $_.name -eq $fileName })) {
                $delUrl = "$assetsUrl/$($existing.id)"
                $delResp = $client.DeleteAsync($delUrl).GetAwaiter().GetResult()
                if (-not $delResp.IsSuccessStatusCode) {
                    $delBody = $delResp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
                    throw "Failed to delete existing asset $fileName ($(([int]$delResp.StatusCode))): $delBody"
                }
            }

            $form = New-Object System.Net.Http.MultipartFormDataContent
            $stream = [System.IO.File]::OpenRead($filePath)
            try {
                $fileContent = New-Object System.Net.Http.StreamContent($stream)
                $fileContent.Headers.ContentType = New-Object System.Net.Http.Headers.MediaTypeHeaderValue('application/octet-stream')
                $form.Add($fileContent, 'attachment', $fileName)
                $uploadUrl = "$assetsUrl?name=$([Uri]::EscapeDataString($fileName))"
                $upResp = $client.PostAsync($uploadUrl, $form).GetAwaiter().GetResult()
                $upBody = $upResp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
                if (-not $upResp.IsSuccessStatusCode) {
                    throw "Failed to upload asset $fileName ($(([int]$upResp.StatusCode))): $upBody"
                }
                $assetObj = $upBody | ConvertFrom-Json
                $uploaded += [pscustomobject]@{
                    name = $assetObj.name
                    url  = $assetObj.browser_download_url
                }
            } finally {
                $stream.Dispose()
                $form.Dispose()
            }
        }

        Write-Output "Release: $($release.html_url)"
        foreach ($item in $uploaded) {
            Write-Output "Asset:   $($item.name) -> $($item.url)"
        }
    } finally {
        $client.Dispose()
    }
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$assetName = 'windows-link-x86_64-pc-windows-msvc.exe'
$checksumName = "$assetName.sha256"

Push-Location $repoRoot
$stageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("windows-link-release-" + [System.Guid]::NewGuid().ToString('N'))
try {
    $metadata = cargo metadata --no-deps --format-version 1 --offline | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) {
        throw "cargo metadata failed with exit code $LASTEXITCODE"
    }
    $pkg = @($metadata.packages | Where-Object { $_.name -eq 'windows-link' }) | Select-Object -First 1
    if (-not $pkg) {
        throw "windows-link package not found in cargo metadata"
    }
    $version = [string]$pkg.version
    if ([string]::IsNullOrWhiteSpace($Tag)) {
        $Tag = "v$version"
    } elseif ($Tag -ne "v$version") {
        throw "Tag $Tag does not match Cargo.toml version $version"
    }

    $null = git rev-parse -q --verify "refs/tags/$Tag" 2>$null
    if ($LASTEXITCODE -ne 0) {
        throw "Git tag $Tag does not exist locally. Run tools/release/bump-patch.ps1 first."
    }

    if (-not $NoBuild) {
        cargo build --release --locked
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release --locked failed with exit code $LASTEXITCODE"
        }
    }

    $builtExe = Join-Path $repoRoot 'target\release\windows-link.exe'
    if (-not (Test-Path -LiteralPath $builtExe)) {
        throw "Release binary not found at $builtExe"
    }

    New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
    $assetPath = Join-Path $stageDir $assetName
    $checksumPath = Join-Path $stageDir $checksumName
    Copy-Item -LiteralPath $builtExe -Destination $assetPath -Force

    $reported = Get-ReportedVersion -ExePath $assetPath
    if ($reported -ne "windows-link $version") {
        throw "Built binary reported '$reported', expected 'windows-link $version'"
    }

    $hash = (Get-FileHash -LiteralPath $assetPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    [System.IO.File]::WriteAllText($checksumPath, "$hash  $assetName`n", $utf8NoBom)
    Write-Output "Prepared $assetName (sha256: $hash)"

    $uri = [System.Uri]$RepoUrl
    $apiReleasesUrl = "$($uri.Scheme)://$($uri.Authority)/api/v1/repos/$($uri.AbsolutePath.Trim('/'))/releases"

    if (-not [string]::IsNullOrWhiteSpace($env:FORGEJO_TOKEN)) {
        Invoke-ForgejoLocalPublish `
            -ApiReleasesUrl $apiReleasesUrl `
            -ReleaseTag $Tag `
            -FilePaths @($assetPath, $checksumPath) `
            -Token $env:FORGEJO_TOKEN
    } else {
        $remoteDir = (ssh -n -o BatchMode=yes $RemoteHost 'mktemp -d /tmp/windows-link-release.XXXXXX').Trim()
        if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($remoteDir) -or -not $remoteDir.StartsWith('/tmp/windows-link-release.')) {
            throw "Failed to create temporary directory on $RemoteHost"
        }
        try {
            scp -o BatchMode=yes -- $assetPath $checksumPath "${RemoteHost}:${remoteDir}/"
            if ($LASTEXITCODE -ne 0) {
                throw "scp to $RemoteHost failed with exit code $LASTEXITCODE"
            }

            $remoteScript = @'
set -euo pipefail
set +x

TMP_DIR="$1"
API_URL="$2"
TAG="$3"
ASSET_NAME="$4"
CHECKSUM_NAME="$5"

cleanup() {
    rm -f -- "$TMP_DIR/$ASSET_NAME" "$TMP_DIR/$CHECKSUM_NAME"
    rmdir -- "$TMP_DIR" 2>/dev/null || rm -rf -- "$TMP_DIR"
}
trap cleanup EXIT

if [ ! -r "$HOME/.config/.secrets" ]; then
    echo "Missing ~/.config/.secrets on remote host" >&2
    exit 1
fi
# shellcheck source=/dev/null
source "$HOME/.config/.secrets"
if [ -z "${FORGEJO_TOKEN:-}" ]; then
    echo "FORGEJO_TOKEN is not set in ~/.config/.secrets" >&2
    exit 1
fi
export FORGEJO_TOKEN

python3 - "$TMP_DIR" "$API_URL" "$TAG" "$ASSET_NAME" "$CHECKSUM_NAME" <<'PY'
import json
import os
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

tmp_dir, api_url, tag, asset_name, checksum_name = sys.argv[1:6]
token = os.environ["FORGEJO_TOKEN"]
auth_header = {"Authorization": f"token {token}", "User-Agent": "windows-link-release/1.0"}

def api_json(method, url, body=None):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = dict(auth_header)
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, (json.loads(raw) if raw else None)
    except urllib.error.HTTPError as exc:
        err_body = exc.read().decode("utf-8", errors="replace")
        return exc.code, err_body

tag_url = f"{api_url}/tags/{urllib.parse.quote(tag, safe='')}"
status, release = api_json("GET", tag_url)
if status == 404:
    status, release = api_json(
        "POST",
        api_url,
        {"tag_name": tag, "name": tag, "draft": False, "prerelease": False},
    )
    if status not in (200, 201):
        sys.stderr.write(f"Failed to create release ({status}): {release}\n")
        sys.exit(1)
elif status != 200:
    sys.stderr.write(f"Failed to get release ({status}): {release}\n")
    sys.exit(1)

release_id = release["id"]
assets_url = f"{api_url}/{release_id}/assets"
status, existing_assets = api_json("GET", assets_url)
if status != 200:
    sys.stderr.write(f"Failed to list assets ({status}): {existing_assets}\n")
    sys.exit(1)

uploaded = []
for name in (asset_name, checksum_name):
    for asset in existing_assets:
        if asset.get("name") == name:
            del_status, del_body = api_json("DELETE", f"{assets_url}/{asset['id']}")
            if del_status not in (200, 204):
                sys.stderr.write(f"Failed to delete existing asset {name} ({del_status}): {del_body}\n")
                sys.exit(1)

    upload_url = f"{assets_url}?name={urllib.parse.quote(name, safe='')}"
    file_path = os.path.join(tmp_dir, name)
    curl_cfg = f'header = "Authorization: token {token}"\n'
    proc = subprocess.run(
        [
            "curl",
            "-fsS",
            "-K",
            "-",
            "-X",
            "POST",
            "-F",
            f"attachment=@{file_path}",
            upload_url,
        ],
        input=curl_cfg,
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        sys.stderr.write(f"Failed to upload asset {name}: {proc.stderr.strip()}\n")
        sys.exit(1)
    uploaded_obj = json.loads(proc.stdout)
    uploaded.append((uploaded_obj["name"], uploaded_obj["browser_download_url"]))

print(f"Release: {release['html_url']}")
for name, url in uploaded:
    print(f"Asset:   {name} -> {url}")
PY
'@
            $remoteScriptLf = $remoteScript -replace "`r`n", "`n"
            $remoteScriptLf | ssh -o BatchMode=yes $RemoteHost "tr -d '\r' | bash -s -- '$remoteDir' '$apiReleasesUrl' '$Tag' '$assetName' '$checksumName'"
            if ($LASTEXITCODE -ne 0) {
                throw "Remote Forgejo publish via $RemoteHost failed with exit code $LASTEXITCODE"
            }
        } finally {
            ssh -n -o BatchMode=yes $RemoteHost "rm -rf -- '$remoteDir'" 2>$null | Out-Null
        }
    }
} finally {
    if (Test-Path -LiteralPath $stageDir) {
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    Pop-Location
}
