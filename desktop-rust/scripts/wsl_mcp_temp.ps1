# Executed only by the QA controllers, using Windows PowerShell -NoProfile.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')

function Assert-QANamespaceAcl([Security.AccessControl.RawSecurityDescriptor] $Acl, [bool] $VolumeRoot) {
    # These are the only accounts trusted to replace objects in the namespace.
    # An effective OWNER RIGHTS ACE is safe only after checking the actual owner.
    $administrators = 'S-1-5-32-544'
    $servicing = 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'
    $trustedOwners = @($owner.Value, $system.Value, $administrators, $servicing)
    if ($null -eq $Acl.Owner -or $Acl.Owner.Value -notin $trustedOwners -or $null -eq $Acl.DiscretionaryAcl) {
        throw 'QA namespace ownership or ACL cannot be verified'
    }
    $trusted = $trustedOwners + 'S-1-3-4' # OWNER RIGHTS
    # GENERIC_ALL, GENERIC_WRITE, WRITE_OWNER, WRITE_DAC, DELETE,
    # WRITE_ATTRIBUTES, DELETE_CHILD and WRITE_EA. In all but the actual
    # volume root also disallow adding entries by an untrusted trustee.
    $unsafe = if ($VolumeRoot) { 0x500d0150 } else { 0x500d0156 }
    foreach ($ace in $Acl.DiscretionaryAcl) {
        if (([int]$ace.AceFlags) -band ([int][Security.AccessControl.AceFlags]::InheritOnly)) { continue }
        if ($ace -isnot [Security.AccessControl.CommonAce] -or $ace.IsCallback) {
            throw 'Unexpected effective QA namespace ACE'
        }
        if ($ace.AceQualifier -eq [Security.AccessControl.AceQualifier]::AccessDenied) { continue }
        if ($ace.AceQualifier -ne [Security.AccessControl.AceQualifier]::AccessAllowed -or
            ($ace.SecurityIdentifier.Value -notin $trusted -and ($ace.AccessMask -band $unsafe))) {
            throw 'QA path can be replaced by an untrusted trustee'
        }
    }
}

function Assert-QALocalDirectory([string] $Path) {
    if ($Path -notmatch '^[A-Za-z]:\\[^\\]' -or [IO.Path]::GetFullPath($Path) -cne $Path -or
        $Path.Substring(2).Contains(':') -or $Path -match '[ .](\\|$)') {
        throw 'Not an absolute local Windows directory'
    }
    $volume = [IO.DriveInfo]::new($Path.Substring(0, 3))
    if ($volume.DriveType -ne [IO.DriveType]::Fixed -or $volume.DriveFormat -cne 'NTFS') {
        throw 'QA requires fixed local NTFS'
    }
    # A mapped or substituted drive letter is not an allowed root.
    $letter = $volume.Name.Substring(0, 2)
    $actual = @(Get-CimInstance -ClassName Win32_Volume -Filter "DriveLetter = '$letter'" -OperationTimeoutSec 5)
    if ($actual.Count -ne 1 -or $actual[0].DriveType -ne 3 -or $actual[0].FileSystem -cne 'NTFS') {
        throw 'QA drive is not a local NTFS volume'
    }
    $ancestry = [Collections.Generic.List[string]]::new()
    for ($current = $Path; $current; $current = [IO.Path]::GetDirectoryName($current)) {
        $ancestry.Add($current)
    }
    # Validate in root-to-leaf order. A checked parent denies altering the
    # next component's name (DELETE_CHILD); the child itself denies DELETE.
    for ($i = $ancestry.Count - 1; $i -ge 0; $i--) {
        $current = $ancestry[$i]
        $attributes = [IO.File]::GetAttributes($current)
        if (-not ($attributes -band [IO.FileAttributes]::Directory) -or
            ($attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'Unsafe QA directory ancestry'
        }
        $acl = [IO.Directory]::GetAccessControl($current,
            [Security.AccessControl.AccessControlSections]'Owner, Access')
        $rawAcl = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
        Assert-QANamespaceAcl $rawAcl ($i -eq $ancestry.Count - 1)
    }
}

$phase = 'KH_WSL_DIRECTORY_PREFLIGHT'
try {
    $parent = $env:KH_WSL_QA_PARENT
    $id = $env:KH_WSL_QA_ROOT_ID
    $name = $env:KH_WSL_QA_DIRNAME
    if ($name -cne 'wsl2-fixture-pair' -and ($id -cnotmatch '^[a-f0-9]{32}$' -or $name -cne "kh-wsl-qa-$id")) {
        throw 'Unexpected QA directory name'
    }
    $owner = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $system = [Security.Principal.SecurityIdentifier]::new('S-1-5-18')

    $phase = 'KH_WSL_DIRECTORY_ANCESTORS'
    Assert-QALocalDirectory $parent

    $phase = 'KH_WSL_DIRECTORY_CREATE'
    $directory = [IO.Path]::Combine($parent, $name)
    if (Test-Path -LiteralPath $directory) { throw 'Refusing existing QA directory' }
    $inherit = [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit'
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetOwner($owner)
    $acl.SetAccessRuleProtection($true, $false)
    foreach ($sid in @($owner, $system)) {
        $rule = [Security.AccessControl.FileSystemAccessRule]::new($sid, 'FullControl', $inherit, 'None', 'Allow')
        $acl.AddAccessRule($rule)
    }
    # Use the .NET Framework overload that applies the ACL at creation, not a
    # permissive mkdir followed by Set-Acl. No parent permissions are changed.
    [void][IO.Directory]::CreateDirectory($directory, $acl)

    $phase = 'KH_WSL_DIRECTORY_VERIFY'
    Assert-QALocalDirectory $directory
    $actualAcl = [IO.Directory]::GetAccessControl($directory)
    $sidType = [Security.Principal.SecurityIdentifier]
    $rules = @($actualAcl.GetAccessRules($true, $true, $sidType))
    if (-not $actualAcl.AreAccessRulesProtected -or $actualAcl.GetOwner($sidType) -ne $owner -or
        $rules.Count -ne 2 -or @($rules.IdentityReference.Value | Sort-Object -Unique).Count -ne 2) {
        throw 'QA directory is not owner/SYSTEM protected'
    }
    foreach ($rule in $rules) {
        if ($rule.IsInherited -or ($rule.IdentityReference -ne $owner -and $rule.IdentityReference -ne $system) -or
            $rule.AccessControlType -ne 'Allow' -or $rule.FileSystemRights -ne 'FullControl' -or
            $rule.InheritanceFlags -ne $inherit -or $rule.PropagationFlags -ne 'None') {
            throw 'Unexpected QA directory access rule'
        }
    }
    $phase = 'KH_WSL_DIRECTORY_PROOF'
    if ($name -cne 'wsl2-fixture-pair') {
        # The same bytes must be visible after WSL translation and inside Rust.
        $marker = [IO.Path]::Combine($directory, '.kh-wsl-qa-root')
        $stream = [IO.File]::Open($marker, 'CreateNew', 'Write', 'None')
        try {
            $bytes = [Text.Encoding]::ASCII.GetBytes($id)
            $stream.Write($bytes, 0, $bytes.Length)
        } finally { $stream.Dispose() }
        $markerAcl = [IO.File]::GetAccessControl($marker)
        $markerAcl.SetOwner($owner)
        [IO.File]::SetAccessControl($marker, $markerAcl)
    }
    [Console]::WriteLine('KH_WSL_PRIVATE_DIRECTORY_READY')
} catch {
    # The controller accepts an exact stage only on nonzero process exit.
    try { [Console]::WriteLine($phase) } finally { exit 1 }
}
