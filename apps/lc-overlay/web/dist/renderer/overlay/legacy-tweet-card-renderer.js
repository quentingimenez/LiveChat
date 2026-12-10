import { attachLoadingIndicator } from '../../../app/core/media-loading.js';
function applyExternalLinkAttributes(root) {
    const links = root.querySelectorAll('a[href]');
    links.forEach((link) => {
        link.setAttribute('target', '_blank');
        link.setAttribute('rel', 'noopener noreferrer');
    });
}
// AUD-A6-002 : ne jamais injecter le HTML distant via innerHTML (exécution de
// scripts tiers). On ne conserve que le texte, extrait d'un document inerte.
function setTweetCardTextContent(node, html) {
    let text = '';
    try {
        const parsed = new DOMParser().parseFromString(`${html || ''}`, 'text/html');
        text = parsed.body ? parsed.body.textContent || '' : '';
    } catch {
        text = '';
    }
    node.textContent = text.replace(/\s+/g, ' ').trim();
}
export function createOverlayLegacyTweetCardRendererUtils(options) {
    function createInlineVideoNode(model, index) {
        const inlineVideo = model.videos[index];
        const inlineItemNode = document.createElement('div');
        inlineItemNode.className = 'overlay-tweet-inline-item';
        const roleLabelNode = document.createElement('div');
        roleLabelNode.className = 'overlay-tweet-inline-label';
        roleLabelNode.textContent = options.getInlineVideoRoleLabel({
            index,
            total: model.videos.length,
            hasReplyContext: model.hasReplyContext,
            currentStatusId: model.currentStatusId,
            sourceStatusId: inlineVideo.sourceStatusId
        });
        inlineItemNode.appendChild(roleLabelNode);
        const videoNode = document.createElement('video');
        videoNode.className = 'overlay-tweet-inline-video';
        videoNode.autoplay = true;
        videoNode.controls = false;
        videoNode.playsInline = true;
        videoNode.preload = 'auto';
        videoNode.dataset.configDurationSec =
            typeof inlineVideo.durationSec === 'number' && Number.isFinite(inlineVideo.durationSec) && inlineVideo.durationSec > 0
                ? `${inlineVideo.durationSec}`
                : '';
        videoNode.muted = true;
        videoNode.dataset.forceMuted = index > 0 ? '1' : '0';
        videoNode.src = inlineVideo.url;
        if (typeof inlineVideo.isVertical === 'boolean') {
            videoNode.dataset.vertical = inlineVideo.isVertical ? '1' : '0';
        }
        // The frame holds the video and its spinner (over the video, not its
        // label) while it waits for data.
        const frameNode = document.createElement('div');
        frameNode.className = 'overlay-tweet-inline-frame';
        frameNode.appendChild(videoNode);
        attachLoadingIndicator({
            element: videoNode,
            container: frameNode,
            document,
            setTimeout: (callback, delayMs) => setTimeout(callback, delayMs),
            clearTimeout: (id) => clearTimeout(id)
        });
        inlineItemNode.appendChild(frameNode);
        return {
            inlineItemNode,
            videoNode
        };
    }
    function createTweetCardDom(params) {
        const { model } = params;
        if (model.videos.length > 0) {
            const container = document.createElement('div');
            container.className = 'overlay-tweet-card overlay-tweet-card-with-video';
            if (model.videos.length > 1) {
                container.classList.add('overlay-tweet-card-with-multi-video');
            }
            const widgetContent = document.createElement('div');
            widgetContent.className = 'overlay-tweet-card-content overlay-tweet-widget';
            setTweetCardTextContent(widgetContent, model.html);
            applyExternalLinkAttributes(widgetContent);
            container.appendChild(widgetContent);
            const inlineMediaNode = document.createElement('div');
            inlineMediaNode.className = 'overlay-tweet-inline-media';
            inlineMediaNode.dataset.count = `${model.videos.length}`;
            const inlineVideoElements = [];
            for (let index = 0; index < model.videos.length; index += 1) {
                const { inlineItemNode, videoNode } = createInlineVideoNode(model, index);
                inlineMediaNode.appendChild(inlineItemNode);
                inlineVideoElements.push(videoNode);
            }
            container.appendChild(inlineMediaNode);
            return {
                container,
                widgetTarget: widgetContent,
                inlineVideoElements
            };
        }
        const container = document.createElement('div');
        container.className = 'overlay-tweet-card';
        const widgetContent = document.createElement('div');
        widgetContent.className = 'overlay-tweet-card-content';
        setTweetCardTextContent(widgetContent, model.html);
        applyExternalLinkAttributes(widgetContent);
        container.appendChild(widgetContent);
        return {
            container,
            widgetTarget: widgetContent,
            inlineVideoElements: []
        };
    }
    return {
        createTweetCardDom
    };
}
