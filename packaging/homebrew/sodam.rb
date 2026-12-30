cask "sodam" do
  version "0.5.0"
  sha256 "89a84741a3c6502c2befbd9cdc547a36d57c3e8a61a6f0cac47d53b6ebd28b9c"

  url "https://github.com/sodahub-org/sodam/releases/download/v#{version}/sodam-#{version}-macos-aarch64.zip"
  name "SodaM"
  desc "Native Qishui Music desktop client"
  homepage "https://github.com/sodahub-org/sodam"

  depends_on macos: :monterey
  depends_on arch: :arm64

  app "SodaM.app"

  zap trash: "~/Library/Application Support/sodam"
end
