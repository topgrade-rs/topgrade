if has("nvim") && exists(":MasonUpdate")
    lua << EOF
local function update_mason()
    local ok, version = pcall(require, "mason.version")
    if not ok or version.MAJOR_VERSION ~= 2 then
        vim.cmd("MasonUpdate")
        return
    end

    local registry = require("mason-registry")
    local refreshed
    registry.update(function(success) refreshed = success end)
    assert(vim.wait(600000, function() return refreshed ~= nil end), vim.env.TOPGRADE_MASON_REGISTRY_TIMEOUT)
    assert(refreshed, vim.env.TOPGRADE_MASON_REGISTRY_FAILED)

    local uv = vim.uv or vim.loop
    local deadline = uv.now() + 1800000
    local function wait_for_packages(done)
        assert(vim.wait(math.max(0, deadline - uv.now()), done), vim.env.TOPGRADE_MASON_PACKAGES_TIMEOUT)
    end

    local pending, failed = 0, false
    for _, pkg in ipairs(registry.get_installed_packages()) do
        local function complete(success, err)
            pending = pending - 1
            if not success then
                failed = true
                print(("Mason %s: %s"):format(pkg.name, tostring(err)))
            end
        end

        pending = pending + 1
        local started, err = pcall(function()
            if pkg:is_installing() then
                wait_for_packages(function() return not pkg:is_installing() end)
            end
            local latest = pkg:get_latest_version()
            if latest == pkg:get_installed_version() or not pkg:is_installable({ version = latest }) then
                complete(true)
                return
            end
            local message = vim.env.TOPGRADE_MASON_UPDATING or "Mason {name}"
            print((message:gsub("{name}", pkg.name)))
            pkg:install({}, complete)
        end)
        if not started then complete(false, err) end
    end
    wait_for_packages(function() return pending == 0 end)
    assert(not failed, vim.env.TOPGRADE_MASON_PACKAGES_FAILED)
end

local ok, err = pcall(update_mason)
if not ok then
    print(tostring(err))
    vim.cmd("cquit 1")
end
EOF
elseif exists(":MasonUpdate")
    echo "MasonUpdate"
    MasonUpdate
endif

" AstroUpdate calls a plugin manager - Lazy as of this writing. So we check for it before
" others. Add to init.lua:
" updater = {
"   skip_prompts = true,
" },
if exists(":AstroUpdate")
    echo "AstroUpdate"
    autocmd User AstroUpdateCompleted quitall
    AstroUpdate
    " Astro includes Lazy etc. So we end early.
    finish
endif

if has("nvim")
    lua << EOF
if vim.pack and next(vim.pack.get(nil, { info = false })) ~= nil then
    if vim.env.TOPGRADE_VIM_PACK_PRUNE == "true" and vim.fn.exists(":packdel") ~= 0 then
        local ok, err = pcall(vim.cmd, "packdel ++all")
        if not ok then
            if tostring(err):find("E5809: Nothing to remove", 1, true) then
                print("No inactive vim.pack packages to prune")
            else
                error(err)
            end
        end
    end
    vim.pack.update(nil, { force = true })
end
EOF
endif

if exists(":NeoBundleUpdate")
    echo "NeoBundle"
    NeoBundleUpdate
endif

if exists(":PluginUpdate")
    echo "Plugin"
    PluginUpdate
endif

if exists(":PlugUpgrade")
    echo "Plug"
    PlugUpgrade
    if $TOPGRADE_FORCE_PLUGUPDATE
        PlugUpdate!
    else
        PlugUpdate
    endif
endif

if exists("*dein#update()")
    echo "dein#update()"
    call dein#update()
endif

if exists(":DeinUpdate")
    echo "DeinUpdate"
    DeinUpdate
endif

if exists(":PaqUpdate")
    echo "PaqUpdate"
    PaqUpdate
endif

if exists(":Lazy")
    echo "Lazy Update"
    Lazy! sync | qa
endif

if exists(':PackerSync')
    echo "Packer"
    autocmd User PackerComplete quitall
    PackerSync
else
    quitall
endif
