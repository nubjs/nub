# `sign` a file with a certificate that is made here and kept in no store, or print the
# `state` of its signature.
param([Parameter(Mandatory)][ValidateSet('sign', 'state')][string]$What, [Parameter(Mandatory)][string]$File)
$ErrorActionPreference = 'Stop'

if ($What -eq 'sign') {
    $key = [Security.Cryptography.RSA]::Create(2048)
    $sha256 = [Security.Cryptography.HashAlgorithmName]::SHA256
    $padding = [Security.Cryptography.RSASignaturePadding]::Pkcs1
    $request = [Security.Cryptography.X509Certificates.CertificateRequest]::new('CN=Example', $key, $sha256, $padding)
    $codeSigning = [Security.Cryptography.OidCollection]::new()
    [void]$codeSigning.Add([Security.Cryptography.Oid]::new('1.3.6.1.5.5.7.3.3'))
    $usage = [Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]::new($codeSigning, $true)
    $request.CertificateExtensions.Add($usage)
    $made = $request.CreateSelfSigned([DateTimeOffset]::Now.AddDays(-1), [DateTimeOffset]::Now.AddDays(1))
    # Windows doesn't sign with a key that was never outside of this process. Read back from
    # a file format, the key gets a container that goes with the object.
    $certificate = [Security.Cryptography.X509Certificates.X509Certificate2]::new($made.Export('Pfx', 'x'), 'x')
    $null = Set-AuthenticodeSignature -FilePath $File -Certificate $certificate -HashAlgorithm SHA256
    $certificate.Dispose()
    exit 0
}

$signature = Get-AuthenticodeSignature $File
switch ($signature.Status) {
    'NotSigned' { 'unsigned' }
    'HashMismatch' { 'broken' }
    # The signature fits the file, and nothing trusts its certificate.
    'UnknownError' { if ($signature.SignerCertificate.Subject -eq 'CN=Example') { 'good' } else { $signature.StatusMessage } }
    default { "$_" }
}
