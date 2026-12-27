param(
    [Parameter(Mandatory = $true)]
    [string]$LiteralPath
)

(Get-AuthenticodeSignature -LiteralPath $LiteralPath).Status
