cask "sodam" do
  version "0.4.3"
  sha256 "b7ec427931c27f58364e0ffd22ff5401f1ca3a6ae3e34e54bfa95f67022fc546"

  url "https://github.com/sodahub-org/sodam/releases/download/v#{version}/sodam-#{version}-macos-aarch64.zip"
  name "SodaM"
  desc "Native Qishui Music desktop client"
  homepage "https://github.com/sodahub-org/sodam"

  depends_on macos: :monterey
  depends_on arch: :arm64

  app "SodaM.app"

  zap trash: "~/Library/Application Support/sodam"
end
